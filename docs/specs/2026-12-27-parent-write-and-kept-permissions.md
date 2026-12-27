# Parent write access, and permissions kept on save by rename: design

**Status:** both rules agreed with the owner on 2026-12-27. Code facts are from `main` at
`f4a353a`. Two PRs, one per rule, then one release candidate.

## Why

Brownie, the first system built on mindmount, reported both while testing. A throwaway test on
`main` showed both: the three moves and deletes in point 1 answered 200, and in point 2 Bob's
read went from 404 to 200 after Alice's save. That test is not kept; each PR adds its own, which
must fail without the fix.

1. **A writer can remove a folder it was only given access to.** Alice can write in
   `/projects/a` and has no access to `/projects`. She can move `/projects/a` into her own
   folder, or delete it, its ACL included. She can also delete `/lock/mid`, a plain folder under
   the closed `/lock`, because everything stored below it is in folders she can write.
2. **A save by rename drops a file's own ACL.** Many programs save by writing a temp file and
   renaming it over the old one. `/wide/secret.md` has its own ACL (Alice only) in a folder
   everyone reads. Alice saves it that way, and everyone can read it.

## Goals

- Write access inside a folder does not let a caller take away or move the folder an admin set up.
- Renaming a file over an existing one that has its own ACL does not change who can read or write
  the file at that path.

## Not in this design

- Keeping the file's id, version list and links on a save by rename. The mount and the ETags
  depend on the file id, so it gets its own spec. The log still shows a `delete` for the replaced
  file.
- Programs that save in two steps: rename `f` to a backup name (or delete it), then put the new
  file at `f`. Nothing is replaced, so the ACL goes with the backup and the new `f` takes the
  folder's ACL, as today. The mount guide says so and advises setting the ACL on the folder.
- Removing rows from the audit log: on hold until Brownie says why it is needed.
- Protecting a folder's content: a caller with write access can still delete every file in it.
- Files: a file with its own ACL can still be deleted or moved by whoever can write it.
- The default root ACL, which stays `tenant:*` read and write (see "What an operator must do").

## Rule 1: moving or deleting a folder that has its own ACL

As in Unix, removing a folder needs write access on the folder above it. Here that applies only
when the folder is, or contains, a folder with its own ACL. Alice can write in `/projects/a` but
not in `/projects`: she can change every file in `a`, but not move or delete `a`.

> To move or delete a folder, the caller needs write access on every carrier in it (as today).
> If it is, or contains, a folder with its own ACL, the caller also needs write access on the
> carrier that governs the folder's physical parent (`acl::parent_carrier`).

**It protects a top-level folder only once the root is closed.** A new tenant's root grants
everyone write, so `/team` can still be moved or deleted by anyone who can write in it. See "What
an operator must do".

One check covers every depth. A carrier folder nested inside another carrier folder has a parent
governed by a carrier in the subtree, and today's check already requires write access on that
one. Only the outermost carrier folders have a parent governed from outside, and they all share
the same one: the carrier of the moved or deleted folder's parent.

| Case | Alice's write access | Today | New |
|---|---|---|---|
| Delete `/projects/a`, which has its own ACL | `a` only | 200 | 403 |
| Move `/projects/a` to `/home/a` | `a`, `/home` | 200 | 403 |
| Delete `/lock/mid`, plain, holding the carrier folder `one` | `one` only | 200 | 403 |
| Delete `/projects/a` | `/projects` and `a` | 200 | 200 |
| Delete `/projects/a/sub`, plain, inherits `a` | `a` | 200 | 200 |
| Delete `/projects/a/sub`, which has its own ACL | `a` and `sub` | 200 | 200 |
| Delete `/team`, which has its own ACL, root still open | the root and `/team` | 200 | 200 |
| Delete `/team`, which has its own ACL, root closed | `/team` only | 200 | 403 |
| Any of these with `fs:admin` | not needed | 200 | 200 |

- **Applies to** `POST /v1/move` and `POST /v1/delete-folder`, the only routes that move or remove
  a folder for a caller who is not an admin. The CLI uses both. The mount uses the move for a
  folder rename; its `rmdir` never deletes a folder on the server.
- **What counts** is a folder that is a carrier, one with no entries included. An anchor that
  only sets a history policy, or is only a link target, does not count.
- **A folder holding only files with their own ACL** does not count, as files are out of scope.
- **The token's `paths`** are not checked against the parent. A token limited to `/projects/a`
  whose principal can write `/projects` may still delete `a`: the rule is about the ACL.
- **Error:** `403 forbidden`, "moving or deleting a folder with its own ACL needs write access on
  the folder above it". Nothing changes. It comes after the write check on the subtree, so a
  caller who gets it can already read every carrier in the subtree, and it reveals nothing hidden.
- **The mount** needs no change. A `403` is `EACCES`, and the kernel already refuses most of these
  renames because the parent is shown as not writable.

### Approaches

- **Check the carrier above the folder (chosen).** One lookup, the same rule as a Unix folder.
- **Require `fs:admin` for a folder with its own ACL.** Simpler to say, but a writer of the whole
  tree could no longer reorganise it, which spec invariant 4 allows on purpose.
- **Check only the folder named in the request.** This is what was asked for. It leaves the
  `/lock/mid` case open.

## Rule 2: a replaced file's own ACL stays

**Replaced** by `2026-12-27-keep-a-file-on-rename-over.md`, in the same release: the replaced file
itself stays, and its ACL with it.

> When `POST /v1/move` with `overwrite` replaces a file that has its own ACL, the moved file takes
> those entries as its own ACL.

| Moved file | Replaced file | Today | New |
|---|---|---|---|
| inherits | inherits | the folder's ACL | the same |
| inherits | own ACL | the folder's ACL | the replaced file's entries |
| own ACL | inherits | its own ACL | the same |
| own ACL | own ACL | its own ACL | the replaced file's entries |

- **The entries are copied whole**, `granted_by` and `created_at` included: nobody granted
  anything new. An empty list stays an empty list (admins only).
- **Access needed:** write on the moved file, on the replaced file, and on the carrier of the
  destination folder. The last one is checked today only when the moved file inherits. It now
  applies whenever the replaced file has its own ACL, because replacing a file changes its folder,
  as in Unix. So no case needs less than today, and the last row of the table needs more.
- **Order:** the entries are copied before the replaced file is deleted, since that delete
  removes them (`ON DELETE CASCADE`). The folder's carrier is checked by name, not through
  `check_destination_carrier_writable`, which skips a moved file that is its own carrier. The
  `move` row's new carrier is the moved file.
- **Log:** the `move` row's context, and only that row's, holds `acl_kept_from`, the replaced
  file's node id. The permissions at the path did not change, so there is no `acl` row for it. The
  `delete` row stays as it is today.
- **When both files have their own ACL**, the moved file's ACL does change. An `acl` row at its old
  path, with the new entries, comes before the `move` row. It also makes mounts list the old
  folder again: a caller who could read only the moved file gets no other line that it is gone.
  The moved file's past follows its new ACL: whoever may read the replaced file may now read the
  moved file's old versions and log rows, its old path included. That is the server spec's rule
  for old versions ("History access"), which a move into a readable folder already follows. The
  caller could write both files.
- **Invariant 4** (only admins change ACL entries) holds for the path: a writer can carry its
  entries over but cannot choose them. The invariant's text gets this exception.
- **Old versions** of the replaced file stay visible to admins only, as today: they belong to a
  file whose carrier is gone. A later spec on keeping the id solves it.
- **A folder restore** by a caller who is not an admin can delete such a file. Alice saves
  `/wide/f` by rename, then restores `/wide` to a moment before the save. She cannot see the old
  `f`, so the restore treats the new one as not there then and deletes it. Today it does so too,
  but the new file has the folder's ACL and Alice can restore it; with its own ACL kept, only an
  admin can. Keeping the file's id on a save by rename removes the cause, so that design must
  cover this case.
- **The mount** needs no change: it already saves by rename through this route.

### Approaches

- **Copy the entries to the moved file (chosen).** Small, no API change, closes the leak now.
- **Keep the replaced file's node and put the new content in it.** This also keeps the id and
  history, but changes the ETag the mount holds after a rename. It is the separate spec.
- **Refuse the rename for callers who are not admins.** Safe, but editors fail to save.

## No schema change

Neither rule needs a migration or a new API field. Both can be rolled back by deploying the
previous version.

## Compatibility

Callers who relied on the old behaviour get a `403` (rule 1), or find the replaced file's ACL on
the file (rule 2). Rule 2 also has one new `403`: both files have their own ACL, and the caller
cannot write the destination folder.
mindmount is at a release candidate, so there is no switch to turn either rule off.

## What an operator must do

Rule 1 protects a folder only when its parent is closed to the caller. A new tenant's root grants
everyone read and write, so a top-level folder with its own ACL, such as `/team`, can still be
moved or deleted by anyone who can write in it. The authentication guide gets this advice: give
the root an empty ACL before relying on top-level folder ACLs.

Closing the root has a cost: callers who are not admins can no longer create top-level entries, or
use anything that inherits the root's ACL. Folders on the way to something readable stay visible,
so they still reach what they may read. We found no place where Brownie sets the root's ACL, so it
has to do this too. The default itself does not change here: that is a wider decision.

## Tests

**Rule 1**, in the server's `it` binary: each row of its table, for move and for delete; a
refusal leaves nodes, ACLs and the log unchanged; a carrier folder with no entries; an anchor
that only sets a history policy is still deletable; with the root closed, Alice still reads and
writes inside `/team`. In the mount's `it` binary: a user who cannot
write the parent gets `EACCES` from a folder rename, and the folder stays.

**Rule 2**, in the server's `it` binary: each row of its table; the entries are equal, with
`granted_by` and `created_at`; a caller without write access on the destination folder is refused
in both "own ACL" rows; the `move` row's context, and that the `delete` row has none; when both
have their own ACL, the `acl` row, and a mount of a caller who could read only the moved file
stops showing it; the carrier invariant after each. The test
`overwriting_a_file_that_is_its_own_carrier_inherits_the_destination_folder` pins the old
behaviour and is rewritten. In the real-mount suite: write a temp file, rename it over a file
with its own ACL, and read the same entries back from `GET /v1/acl`.

The real-mount suite runs in open mode, where every caller is an admin. So refusals are tested in
the mount's `it` binary, which has real users, and not there.

## Documents

- Server spec: "Move", "Delete" and invariant 4.
- Mount spec: one line under "Rename".
- Guides: `authentication.md` (both rules and the root advice), `mount.md` (rename over a file,
  and the two-step save).

## Release

The owner publishes `0.0.1-rc.2` after both PRs merge. The release notes name both changes and
the root advice.
