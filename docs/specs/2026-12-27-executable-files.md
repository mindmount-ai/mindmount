# Executable files

**Status:** approved by the owner on 2026-12-27; then changed after two reviews (how the flag travels,
not what users see).

## Problem

`chmod +x run.sh` on a mount succeeds and does nothing. The file still shows as `rw-r--r--`, and
`./run.sh` fails with "Permission denied". Programs that check the bit fail too, and `git` commits
every script as not executable.

## Goal

1. `chmod +x run.sh` makes `run.sh` executable on every mount, and it stays so after a remount.
2. A program always runs as the user who starts it. No file on a mount can change that. If root
   starts it, it runs as root.
3. A machine can turn execution off: `mindmount mount --no-exec`.

### Not in scope

- The other permission bits, owners and folder modes. They stay as they are: `chmod` and `chown`
  accept them and store nothing.
- Different answers for different Linux users. The ACL decides who can read a file, and everybody who
  can read it can run it.
- The flag in the file history. A restore into an existing file keeps the file's flag.
- A CLI command for the flag. `mindmount stat` shows it.

## Who a program runs as

A *setuid* program runs as the owner of its file, not as the user who starts it. That is the way an
agent could get root rights from somebody else's machine. The mount option `nosuid` tells the kernel
to ignore it.

| Threat | Answer |
|---|---|
| An agent marks a program setuid, and the mount shows root as the owner | The setuid, setgid and sticky bits are never stored and never shown. FUSE is mounted with `nosuid` today; the NFS mount gets it too, on both systems |
| An agent gives a file to root with `chown` | `chown` stores nothing. The mount's own `--uid` and `--gid` set the owner |
| An agent gives a program extra rights with file capabilities (root rights stored on a file) | The mount stores no extended attributes, and `nosuid` ignores them |
| **Root starts an agent's script on another machine** | **It runs as root** |

The last row needs care. The flag is shared, so one agent's `chmod +x` makes `./run.sh` work on every
machine, for root too. `--no-exec` stops that on the machine that uses it. It does not stop
`bash run.sh` or `python x.py`, which work today and need no flag. No file system can stop those.

The production guide says: use `--no-exec` on machines where an administrator works as root, and run
agents as a normal user. The help text of `--no-exec` says what it does not stop.

## The flag on the server

- A new column: `nodes.executable BOOLEAN NOT NULL DEFAULT false`, in a new migration. Existing files
  are not executable. Only a file can have it.
- `EntryMeta` gets `executable`: `true` or `false` for a file, `null` for a folder, a link and a
  point-in-time read. A server from before this change leaves it out.
- `PATCH /v1/executable` with `{path, executable, node_id?}` sets it, and answers with the entry. It
  needs write access to the file and follows links, as `PATCH /v1/metadata` does. With `node_id`, it
  answers `412` and changes nothing when the path holds another file. A flag that already has the
  value changes nothing and writes no row to the change log.
- A save can set it too: `PUT` with the header `x-mindmount-executable: true` or `false`, and a put in
  a batch with the field `executable`. Without them the save keeps the flag.
- `POST /v1/move` takes an optional `executable`. A move over an existing file sets it on the file that
  stays, in the same transaction. Without it, that file keeps its own flag, as it keeps its metadata.
  With it on any other move the answer is `400`.
- **`PATCH /v1/executable` does not change the version, the ETag, `modified_at` or `modified_by`.** This
  differs from `PATCH /v1/metadata`. The content is the same, and with a new ETag a `chmod` during
  another program's save would make that save fail.
- The change log gets a `metadata` row with who did it. A new kind of row would break clients that do
  not know it.
- A `PATCH` of the content, an edit and a restore keep the flag. A new file and a copy to a new path
  start as not executable. A move to a free name takes the flag with it.
- The migration also replaces the function `mindmount_feed_groups`, which lists the columns of a file in
  its return type. It is dropped and made again, with its rights.

## The mount

**What shows.** An executable file has an `x` for every `r`: `rwxr-xr-x`, or `r-xr-xr-x` when it is not
writable.

**`chmod`.** The owner's `x` bit is the flag, so `chmod 700` shows as `755`, and `chmod g+x` alone does
nothing. Only a change of the flag has an effect. Without write access that is `EACCES`, and on a
read-only mount `EROFS`. Every other `chmod` succeeds as today, on folders too.

- **The file is on the server:** the mount sends `PATCH /v1/executable` with the file's id and waits for
  the answer. A failure is the error of `chmod`.
- **The file's first save is still waiting:** the flag joins that save. It is shown at once.
- **A save is on its way, the first or a later one:** `chmod` waits for it, then sends the request.
  The answer of that save would otherwise show the flag from before the `chmod`.
- **The file was deleted while open:** the flag stays in this mount.

**Creating a file.** `git`, `cp` and compilers create a file with mode `755` and never call `chmod`. So
the first save of a file created here carries the flag from the create's mode, `false` included.
Example: `rm tool; echo data > tool` reaches the server as one save of the old file, and must not
leave it executable. The mode counts only when the file is new. An exclusive NFS create carries no
mode; its `SETATTR` follows.

The flag is part of the save, so it needs no error handling, no retry and no flush at shutdown of its
own, and other machines never see the script without it.

**A rename over a file.** On a local disk `mv new.sh run.sh` leaves `run.sh` with the flag of `new.sh`,
and editors and `git` depend on it. So the mount sends the moved file's flag with the move. Example:
`sed -i` on an executable script writes a temp file, copies the mode to it and renames it. The script
stays executable.

The server does not do this by itself. A mount with `--no-exec`, or an older one, shows every file as
not executable. A `sed -i` there would make the script not executable for everybody.

**Another machine's `chmod`.** The change feed already sends the entry again after a `metadata` row. The
mount ignores a line with a version it holds (`2026-11-16-change-feed.md`, decision 5), so that rule
also compares the flag. For the same version and another flag, the mount drops its record and asks
the server again. A line that arrives while this mount's own `chmod` is on its way does the same,
since nothing tells which of the two is newer.

**Local-only files** keep the flag in the mount's memory, with the file's inode. The mode of the file in
the work folder does not change.

**NFS (macOS).** `SETATTR` and `CREATE` carry the mode, as above. `ACCESS` grants
"execute" for every file on a writable mount today, and for none on a read-only one. It will grant it
for executable files and folders, on both.

## `--no-exec`

Every file shows as not executable, as on all mounts today. Linux then refuses `./run.sh`, for root
too. The mount ignores the `x` bit in `chmod` and sends no flag with a move. A file created there is not
executable.

It does not use the kernel's `noexec` option. That option also stops programs from loading native
libraries from the mount, and Python packages in a `.venv` there would break. The mount has no
option for the kernel's stricter `noexec`.

**Cost:** in a git repository made on a normal mount, `git status` on a `--no-exec` mount shows every
executable script as changed. `git config core.fileMode false` stops that.

## Versions that do not match

| Server | Mount | Result |
|---|---|---|
| New | Old | As today: nothing is executable, and nothing changes the flag |
| Old | New | As today: the entry has no `executable`, so the mount sends nothing and `chmod` succeeds |

An older server refuses a whole batch with a field it does not know, and the mount then drops the
content. So the mount puts `executable` in a batch or a move only after a file's entry from this server
carried the field. Until then it saves a new executable file with a single `PUT`, whose unknown header
an older server ignores.

Upgrade every server instance first, then the mounts. Before a return to an older server, stop the
newer mounts.

After the upgrade, repositories that `git` made on an older mount keep `core.fileMode false` in their
config. `git config core.fileMode true` turns the bit on for them.

## Rejected

- **A key in `metadata`.** An app that replaces a file's metadata would delete the flag.
- **The mount's memory only.** A remount loses it, and other machines never see it.
- **Every file executable.** `chmod` would still mean nothing, and `git` would show every file as
  changed.
- **The flag per mount, not shared.** It would keep one agent's `chmod` from other machines, but a remount
  would lose it, and a checked-out repository would work on one machine only.
- **A request of its own after each save and rename.** Other machines would see the script without its
  flag, and the request could be lost, or reach another file that took the name.
- **Execution off by default.** Safer for an administrator's machine, but the owner chose that programs
  run as on any folder, with a flag for strict machines.

## Known limits

- A script brought back after a delete is not executable: run `chmod +x` again.
- A `metadata` row in the change log does not say that it was the flag, or its new value.
- When a program is replaced while it runs, by a write into the same file, the running copy can crash.
  Linux prevents that on a local disk but not across machines. A rename over the file has the same
  effect here, because it is a save of the same file.

## Tests

- **Server:** the default; set and clear; no write access; the version and ETag stay; each kind of save
  keeps it; a move to a free name and over a file; one `metadata` row, and none without a change; a
  feed line after it; another file at the path; the migration from an empty database.
- **Mount core:** each rule above, with `--no-exec` for `chmod`, create and rename, a server that leaves
  `executable` out (no field in a batch or a move), a `chmod` before, during and after the first save,
  `rm` and create of one name, two mounts that change the flag at once, and an unmount right after a
  copy.
- **Real mount (Linux):** `./run.sh` runs as the calling user, for a normal user and for root; after a
  remount and on a second mount; `sed -i` and `git` keep the bit; a file with `chmod 6755` shows no
  setuid bit, and a program with it, on a mount whose files show as root's, runs as the caller;
  `--no-exec` refuses it for root, and a native library still loads. The list of expected `pjdfstest`
  failures is updated.
- **NFS:** the same on Linux in containers, `ACCESS` after another machine's `chmod`, and a short check on
  the hosted Mac, `nosuid` included.
- **Docs:** both design specs, the mount, macOS, API and production guides, and the README.
