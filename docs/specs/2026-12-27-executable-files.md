# Executable files

**Status:** draft, waiting for the owner's approval.

## Problem

`chmod +x run.sh` on a mount succeeds and does nothing. The file still shows as `rw-r--r--`, and
`./run.sh` fails with "Permission denied". Programs that check the bit fail too, and `git` commits
every script as not executable.

## Goal

1. `chmod +x run.sh` makes `run.sh` executable on every mount, and it stays so after a remount.
2. A program always runs as the user who starts it. Nothing on a mount can make it run as another
   user, root included.
3. A machine can turn execution off: `mindmount mount --no-exec`.

### Not in scope

- The other permission bits, owners and folder modes. They stay as they are: `chmod` and `chown`
  accept them and store nothing.
- Different answers for different Linux users. The ACL decides who can read a file, and everybody who
  can read it can run it.
- The flag in the file history. A restore into an existing file keeps the file's flag. A file brought
  back after a delete is not executable.
- A CLI command for the flag. `mindmount stat` shows it.

## Who a program runs as

| Threat | Answer |
|---|---|
| An agent marks a program setuid, so that it runs as its owner, and the mount shows root as the owner | The setuid, setgid and sticky bits are never stored and never shown. Both mount types are also mounted with `nosuid`. FUSE has it today; the NFS mount gets it on both systems |
| An agent gives a file to root with `chown` | `chown` stores nothing. The mount's own `--uid` and `--gid` set the owner |
| An agent gives a program extra rights with file capabilities | The mount stores no extended attributes, and `nosuid` ignores them |
| **Root starts an agent's script on another machine** | **It runs as root.** No file system can prevent this in full: `bash run.sh` needs no executable bit, today included. `--no-exec` stops `./run.sh`, for root too |

The production guide says: use `--no-exec` on machines where an administrator works as root, and run
agents as a normal user.

## The flag on the server

- A new column: `nodes.executable BOOLEAN NOT NULL DEFAULT false`, in a new migration. Existing files
  are not executable. Only a file can have it.
- `EntryMeta` gets `executable`: `true` or `false` for a file, `null` for a folder, a link and a
  point-in-time read. A server from before this change leaves it out.
- `PATCH /v1/executable` with `{path, executable}` sets it, and answers with the entry. It needs write
  access to the file and follows links, as `PATCH /v1/metadata` does. A flag that already has the
  value changes nothing and writes no row to the change log.
- **The version, the ETag, `modified_at` and `modified_by` do not change.** The content is the same.
  With a new ETag, a `chmod` during another program's save would make that save fail.
- The change log gets a `metadata` row with who did it. A new kind of row would break clients that do
  not know it.
- Every save keeps the flag: `PUT`, `PATCH`, a batch, an edit and a restore. A new file and a copy to
  a new path start as not executable. A move to a free name takes the flag with it.
- A move over an existing file keeps the flag of the file that stays, as it keeps its metadata. The
  mount then sets the right one (below).

## The mount

**What shows.** An executable file has an `x` for every `r`: `rwxr-xr-x`, or `r-xr-xr-x` when it is not
writable.

**`chmod`.** The owner's `x` bit is the flag, so `chmod 700` shows as `755`, and `chmod g+x` alone does
nothing. The mount sends a request only when the flag changes. Without write access that is `EACCES`,
and on a read-only mount `EROFS`. Every other `chmod` succeeds as today.

**Creating a file with the bit.** `git`, `cp` and compilers create a file with mode `755` and never call
`chmod`. The mount reads the mode of the create too.

**A file not saved yet.** The mount shows the flag at once and sends it right after the file's first
save. This is a request of its own, not a new field of the batch, because an older server refuses a
whole batch with a field it does not know. If it fails for good, the reason goes to
`.mindmount/errors`, as for a save.

**A rename over a file.** On a local disk `mv new.sh run.sh` leaves `run.sh` with the flag of `new.sh`,
and editors and `git` depend on it. After such a rename the mount sets the flag of the moved file,
when the two differ. Example: `sed -i` on an executable script writes a temp file, copies the mode to
it and renames it. The script stays executable.

The server cannot do this itself. A mount with `--no-exec`, or an older one, shows every file as not
executable. A `sed -i` there would make the script not executable for everybody.

**Another machine's `chmod`.** The change feed already sends the entry again after a `metadata` row. The
mount ignores a line with a version it holds, so the line rule also compares the flag. For the same
version and another flag, the mount drops its record and asks the server again.

**Local-only files** keep the flag in the mount's work folder, for as long as the file is there.

**NFS (macOS).** `SETATTR` and `CREATE` carry the mode, as above. `ACCESS` answers "may execute" for
every file today; it will do so only for executable files and folders.

## `--no-exec`

Every file shows as not executable, as on all mounts today. Linux then refuses `./run.sh`, for root
too. The mount ignores the `x` bit in `chmod`, creates and renames, so it never changes the flag that
other machines see.

It does not use the kernel's `noexec` option. That option also stops programs from loading native
libraries from the mount, and Python packages in a `.venv` there would break.

**Cost:** in a git repository made on a normal mount, `git status` on a `--no-exec` mount shows every
executable script as changed. `git config core.fileMode false` stops that.

## Versions that do not match

| Server | Mount | Result |
|---|---|---|
| New | Old | As today: nothing is executable, and nothing changes the flag |
| Old | New | As today: the entry has no `executable`, so the mount sends nothing and `chmod` succeeds |

Upgrade the server first, then the mounts.

After the upgrade, repositories that `git` made on an older mount keep `core.fileMode false` in their
config. `git config core.fileMode true` turns the bit on for them.

## Rejected

- **A key in `metadata`.** An app that replaces a file's metadata would delete the flag.
- **The mount's memory only.** A remount loses it, and other machines never see it.
- **Every file executable.** `chmod` would still mean nothing, and `git` would show every file as
  changed.
- **Execution off by default.** Safer for an administrator's machine, but the owner chose that programs
  run as on any folder, with a flag for strict machines.

## Known limits

- Other machines can see a new script for a moment without its flag, between its save and the flag's
  request. The same goes for a rename over a file.
- Many executable files cost one small request each. If that shows in the benchmarks, the mount can
  send them in batches.
- When a program is replaced while it runs, by a write into the same file, the running copy can crash.
  Linux prevents that on a local disk but not across machines. A rename over the file has the same
  effect here, because it is a save of the same file.

## Tests

- **Server:** the default; set and clear; no write access; the version and ETag stay; each kind of save
  keeps it; a move to a free name and over a file; one `metadata` row, and none without a change; a
  feed line after it; the migration from an empty database.
- **Mount core:** each rule above, with `--no-exec` for `chmod`, create and rename, a server that leaves
  `executable` out, and a `chmod` between a write and its save.
- **Real mount (Linux):** `./run.sh` runs as the calling user, for a normal user and for root; after a
  remount and on a second mount; `sed -i` and `git` keep the bit; a file with `chmod 6755` shows no
  setuid bit, and a program with it, on a mount whose files show as root's, runs as the caller;
  `--no-exec` refuses it for root, and a native library still loads. The list of expected `pjdfstest`
  failures is updated.
- **NFS:** the same on Linux in containers, and a short check on the hosted Mac.
- **Docs:** both design specs, the mount, macOS, API and production guides, and the README.
