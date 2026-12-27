# Parent write access, and permissions kept on save by rename: design

**Status:** both rules agreed with the owner on 2026-12-27. Code facts are from `main` at
`f4a353a`. Two PRs, one per rule, then one release candidate.

## Why

Brownie, the first system built on mindmount, reported both while testing. Each was reproduced
on `main` with a test.

1. **A writer can remove a folder it was only given access to.** Alice can write in
   `/projects/a` and has no access to `/projects`. She can move `/projects/a` into her own
   folder, or delete it, its ACL included. She can also delete `/lock/mid`, a plain folder under
   the closed `/lock`, because everything stored below it is in folders she can write.
2. **A save by rename drops a file's own ACL.** Many programs save by writing a temp file and
   renaming it over the old one. `/wide/secret.md` has its own ACL (Alice only) in a folder
   everyone reads. Alice saves it that way, and everyone can read it.

## Goals

- Write access inside a folder does not let a caller take away or move the folder an admin set up.
- A save by rename never changes who can read or write the file at that path, when that file has
  its own ACL.

## Not in this design

- Keeping the file's id, version list and links on a save by rename. The mount and the ETags
  depend on the file id, so it gets its own spec. The log still shows a `delete` for the replaced
  file.
- Removing rows from the audit log.
- Protecting a folder's content: a caller with write access can still delete every file in it.
- Files: a file with its own ACL can still be deleted or moved by whoever can write it.
- The default root ACL, which stays `tenant:*` read and write (see "What an operator must do").

## Rule 1: moving or deleting a folder that has its own ACL

> To move or delete a folder, the caller needs write access on every carrier in it (as today).
> If it is, or contains, a folder with its own ACL, the caller also needs write access on the
> carrier that governs the folder's parent.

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
| Any of these with `fs:admin` | not needed | 200 | 200 |

- **Applies to** `POST /v1/move` and `POST /v1/delete-folder`, so also to the CLI and the mount.
  They are the only routes that remove or move a folder for a caller who is not an admin.
- **What counts** is a folder that is a carrier, one with no entries included. An anchor that
  only sets a history policy, or is only a link target, does not count.
- **A folder holding only files with their own ACL** does not count, as files are out of scope.
- **The token's `paths`** are not checked against the parent. A token limited to `/projects/a`
  whose principal can write `/projects` may still move `a`: the rule is about the ACL.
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
  applies whenever the replaced file has its own ACL, so no case needs less than today. The last
  row of the table needs more.
- **Log:** the `move` row's context holds `acl_kept_from`, the replaced file's node id. No `acl`
  row is written: the permissions at the path did not change, and an `acl` row would show an ACL
  change nobody made. The `delete` row stays as it is today.
- **Invariant 4** (only admins change ACL entries) holds for the path: a writer can carry its
  entries over but cannot choose them.
- **Old versions** of the replaced file stay visible to admins only, as today: they belong to a
  file whose carrier is gone. A later spec on keeping the id solves it.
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

Callers who relied on the old behaviour get a `403` (rule 1) or keep a narrower ACL (rule 2).
mindmount is at a release candidate, so there is no switch to turn either rule off.

## What an operator must do

Rule 1 protects a folder only when its parent is closed to the caller. A new tenant's root grants
everyone read and write, so a top-level folder with its own ACL, such as `/team`, can still be
moved or deleted by anyone who can write in it. The authentication guide gets this advice: give
the root an empty ACL before relying on top-level folder ACLs. Folders on the way to something
readable stay visible, so callers still reach what they may read. Brownie has to do this too.

## Tests

**Rule 1**, in the server's `it` binary: each row of its table, for move and for delete; a
refusal leaves nodes, ACLs and the log unchanged; a carrier folder with no entries; an anchor
that only sets a history policy is still deletable. In the mount's `it` binary: a user who cannot
write the parent gets `EACCES` from a folder rename, and the folder stays.

**Rule 2**, in the server's `it` binary: each row of its table; the entries are equal, with
`granted_by` and `created_at`; a caller without write access on the destination folder is refused
in both "own ACL" rows; the `move` row's context; the carrier invariant after each. The test
`overwriting_a_file_that_is_its_own_carrier_inherits_the_destination_folder` pins the old
behaviour and is rewritten. In the real-mount suite: write a temp file, rename it over a file
with its own ACL, and read the same entries back from `GET /v1/acl`.

The real-mount suite runs in open mode, where every caller is an admin. So refusals are tested in
the mount's `it` binary, which has real users, and not there.

## Documents

- Server spec: "Move", "Delete" and invariant 4.
- Mount spec: one line under "Rename".
- Guides: `authentication.md` (both rules and the root advice), `mount.md` (rename over a file).

## Release

The owner publishes `0.0.1-rc.2` after both PRs merge. The release notes name both changes and
the root advice.
