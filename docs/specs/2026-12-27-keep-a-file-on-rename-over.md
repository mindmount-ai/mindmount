# Keep a file when another is renamed over it

Status: draft. Follows `2026-12-27-parent-write-and-kept-permissions.md`; it replaces that spec's
rule 2 and finishes the request the rule started.

## Problem

Many programs save by writing a temp file and renaming it over the old one. For the server that
replaces one file with another. `report.md` has 10 versions; an editor saves it that way. Then:

- `report.md` has a new id, and its version list starts again. The 10 versions belong to the old id.
- The log shows a delete of `report.md` that nobody made.
- Links to `report.md` are gone.
- If `report.md` had its own ACL, only admins can read the 10 versions, and a folder restore by its
  own writer can delete the file.

## Goal

Renaming a file over an existing file is a save of the existing file. It keeps its id, versions,
links, ACL, metadata and external key, and gets the moved file's content. The moved file ends as a
deleted file at its old path.

### Not in scope

- Saves that do not replace a file: rename `f` to a backup name (or delete it), then put a new `f`.
- Telling an editor's save from `mv draft.md report.md`. The server cannot, so both follow the rule.
- Joining version lists that earlier renames already split.
- Moves of folders, and moves to a free name. They stay as they are.

## The rule

`POST /v1/move` with `overwrite`, when a file moves onto a file, does this in one transaction:

1. **Checks:** as today, in the same order, up to `target_if_match`. The caller needs write access on
   both files. Write access on the destination's folder is no longer needed on its own: the folder
   keeps the same file, so this is the same as a `PUT` to it. (Rule 2 asked for it because the
   folder's file changed.)
2. **Content:** the destination file gets the moved file's content by reference, as
   `store/copy.rs` does it. No chunk is uploaded or copied. Its version number goes up by one. Its
   `media_type` becomes the moved file's if that has one.
3. **The moved file is deleted**, as `DELETE /v1/files` does it: its links go too, and its history
   ends at its old path.

### ACL

| Destination has its own ACL | Moved file has its own ACL | Result |
|---|---|---|
| yes | no or yes | the destination's stays; nothing is copied |
| no | no | the destination keeps its folder's |
| no | yes | the destination takes over the moved file's entries |

The last row is as it is today. Without it, a file only Alice can read would become readable by the
whole folder. It writes an `acl` row at the destination. The destination's old versions then follow
the new ACL, as the server spec says for every file ("History access"). A caller who can write both
files could already give the same readers that content.

### History

- **The destination** gets a version of kind `save` when its folder is versioned now, by the rules of
  any save: it merges into the caller's version of the same minute, and content equal to the old
  makes no version. Elsewhere its newest version ends, as for any save.
- **The moved file** gets a delete version, or its newest version ends, by the policy at its old path.
- No `move` version is made. `move` stays for a file that changes its path.

### Log and feed

Two rows with one `operation_id`: `write` on the destination, then `delete` on the moved file at its
old path, plus `unlink` rows for links to the moved file. There is no `move` row and no
`acl_kept_from`. Neither row names the other path: a reader of the destination may not be allowed to
know the source's.

The feed needs no new line: a mount already handles a write and a delete.

### Answer

`MoveResponse` gets one optional field, set only when a file was replaced:

```json
{"from": "/d/tmp", "to": "/d/report.md", "moved": 1,
 "replaced": {"entry": {"...": "the destination's metadata, as from stat"},
              "source_etag": "\"<moved id>:<version>\""}}
```

`source_etag` is the version of the moved file whose content was taken. A stored answer without the
field still reads.

## The mount

After a rename over a file, the inode of the temp file is the one at the new name, as today, and the
program may still have it open. Everything the mount keeps for that inode names the temp file's id,
which is gone. The mount moves it to the new version from the answer:

1. **The base of the next save** (`served`, and the write buffer's base) becomes the new ETag. Bytes
   written and not saved yet stay as they are. Without this, a program that renames its temp file and
   writes on through the same descriptor loses that write with `ESTALE`.
2. **Read handles on a large file** are pinned to an ETag. They move to the new one, so they go on
   reading.
3. **Caches:** the whole-file copy, the kept manifest and the kernel's pages count as the new version,
   so reading a file just saved downloads nothing, as today.
4. **The metadata** in the answer is kept as the mount's own change, which saves the next `stat`.

Each step applies only to state whose ETag is `source_etag`. If another machine changed the temp file
just before the rename, the mount's copy is not what the server used, and it stays as it is: the next
save or read fails with `ESTALE`, as any lost race does.

**Handles on the replaced file** keep their old content as today: a small file from the open cached
copy, a write buffer as an orphan that is never saved. A large file not in the cache fails with
`ESTALE`, also as today.

**Other mounts** see a save of `report.md`. An edit there that is not saved yet fails with `ESTALE`,
as when anyone else saves.

## Failure and concurrency

- One transaction: a refused or failed move changes neither file.
- Path locks are those of a move (both paths exclusive). The two node rows are locked in id order,
  as a copy locks them, before any version or folder row.
- A retry with the same idempotency key gets the first answer, `replaced` included.
- The temp file's chunk ids go to the delete queue as in any delete. The worker keeps every chunk
  another file or version still holds, so the destination's content is safe.

## Order of upgrade

No migration. The three mixed cases:

| Server | Mount | Effect |
|---|---|---|
| new | new | as above |
| old | new | no `replaced` in the answer: the mount does what it does today |
| new | old | a program that writes on through the temp file's descriptor after the rename gets `ESTALE`; other saves work |

So upgrade the mounts first, or both together. The release notes say so.

## Approaches

- **Keep the old file and put the content in it (chosen).** Id, versions, links, ACL and log are right
  without extra rules, and rule 2's copying of ACL entries is needed in one case only.
- **Keep the moved file and give it the old versions.** The mount needs no change. But the id still
  changes, the log still shows the false delete, links need code of their own, and version rows are
  rewritten on each save.
- **Only for names that look like temp files.** Editors use many names, and the result of a `mv` would
  depend on a guess.

## Costs

- An inline file's content (up to the inline limit) is copied inside Postgres on each rename-over. A
  move of the row alone does not do that. The statement counts are pinned by a test.
- `mv draft.md report.md` leaves `draft.md`'s versions under `draft.md`, as a deleted file, instead of
  bringing them along.

## Tests

Server (`moves.rs`, `history/`):

- id, version list, links, metadata, external key and `created_at` stay; the version number goes up
  by one; content is the moved file's (inline text, inline binary, chunked).
- the four ACL cases, with who can read the file and its old versions.
- write access on the file but not on its folder: 200. No write access on either file: refused, and
  nothing changed.
- history on at both paths, one path, neither; equal content; two saves by rename in one minute.
- the log rows, their order and shared `operation_id`; no `move` row.
- **the folder restore case:** Alice saves `/wide/f` (own ACL) by rename, then restores `/wide` to a
  moment before. `f` is there with its old content.
- after the delete queue ran, a chunked destination still reads in full.
- a keyed retry answers the same; `412` and `403` change nothing; two opposite rename-overs at once
  do not deadlock.

Mount (`crates/mindmount-mount/tests/it/`), FUSE core and NFS:

- write, rename over, write on through the same descriptor, close: the second write is saved.
- a read handle on a large temp file goes on reading after the rename.
- reading after a save by rename sends no content request.
- a handle on the replaced small file still reads the old content.
- the temp file changed on another machine just before the rename: no wrong content is shown.
- a server answer without `replaced`: works as today.

Real mount (`docker/mount-e2e`): `mkstemp` + `os.replace`, `sed -i` and a vim save keep the node id and
add a version.

## Documents

Server spec ("Move": Overwrite and Audit, invariant 4, History), mount spec ("Rename"), API,
authentication, file history and mount guides, and a note in the earlier spec that rule 2 is replaced.
