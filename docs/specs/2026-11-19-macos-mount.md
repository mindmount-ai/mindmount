# macOS mount: design

**Status:** designed on 2026-11-19 by the tech lead with the owner proxy, from the scope the
owner agreed on 2026-11-19 in a grilling session (internal initiative note, eight decisions,
taken as given here and marked "owner decision"). The owner asked to go from this spec
straight to the plan, without waiting for his review of it; his review comes on the issue
and the PR. Code facts are from `main` at `6be2e04`.

## Goal

Alice mounts a company folder on her Mac with `mindmount mount <dir>`. Her own tools and an
agent such as Claude Code read and write it as a local folder. The mount is a small NFSv3
server inside the `mindmount` process, on `127.0.0.1`, mounted with the `mount_nfs` that
ships with macOS: no kernel extension, nothing else to install.

The same NFS code runs on Linux, where it is tested in Docker with `mount -t nfs`. Linux
keeps FUSE as its default.

## Why

- A developer's agent works in a folder on the developer's Mac. Today the mount is Linux
  only, so a Mac user needs a Linux container to use mindmount files with ordinary tools.
- With a mount, `AGENTS.md` and `CLAUDE.md` are picked up and the agent's own Grep, Glob,
  Read and Edit work unchanged: nothing about mindmount has to be taught to the model.
- On macOS the alternatives cost more (owner decision 2): FUSE-T is free only for
  non-commercial use and its source is not open; macFUSE needs a kernel extension, which
  needs the user to lower the Mac's security settings. A local NFS server needs neither.
  Turso AgentFS and Hugging Face's hf-mount ship the same mechanism.

## Decisions taken as given (owner, 2026-11-19)

1. **Audience:** a developer's Mac for local work. Agents that run unattended on a Mac, at
   the Linux bar, are a later step.
2. **Mechanism:** an in-process NFSv3 server over the same kernel-free core as the Linux
   mount (`crates/mindmount-mount/src/core/`). The `nfsserve` crate (BSD-3-Clause) is
   vendored and owned by us.
3. **The bar:** `ls`, `cat`, `grep`, glob, create, edit, rename and delete, plus
   `git status`, `git clone` and `npm install` in the mount, checked by e2e workloads, not by
   pjdfstest. The mount subscribes to the change feed as on Linux. Freshness (feed plus the
   NFS client's attribute cache, set with `actimeo`) is measured and stated in the docs, not
   promised in advance.
4. **Saves:** `nfsserve` has no `COMMIT` and answers every `WRITE` as stable, so the client
   never sends `COMMIT`. "The mount decides when to upload, on an idle time or a size limit,
   as group commit does on Linux. The proof step shows whether this feels right."
5. **macOS junk names** (`.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`,
   `.TemporaryItems`, `.apdisk`, `.VolumeIcon.icns`) are accepted, kept local and never
   uploaded. A new setting `local_only_names` holds the globs; its default follows the
   backend (these names on `nfs`, empty on `fuse`). The server gets no ignore list: a server
   that silently drops a name loses data for API users.
6. **One command:** `mindmount mount <dir> --backend fuse|nfs`. The default is `fuse` on
   Linux and `nfs` on macOS; macOS refuses `fuse` with a clear message. Same settings and
   flags. It runs in the foreground; Ctrl-C or `umount <dir>` stops it. "Mount options
   follow Turso AgentFS (`locallocks,vers=3,tcp,port=,mountport=,soft` with short
   timeouts), to be measured."
7. **Tests:** Linux e2e in Docker with `mount -t nfs` is the merge gate. A hosted macOS
   runner runs a small smoke test (mount, write, read, `git status`) as a flagged extra,
   skipped with a visible warning if it cannot mount NFS. Nothing is mounted on a
   developer's Mac. `--backend nfs` on Linux is supported for tests and as a fallback, with
   no promise of parity with FUSE.
8. **The proof comes first, and a failure stops the work:** the vendored `nfsserve` serves a
   fixed tree on Linux, is mounted, and survives `git clone`, an editor-style save (write a
   temp file, rename) and `npm install`. It also checks whether a non-root user can mount on
   macOS. If it fails, the work stops and the owner re-scopes.

## Evidence

Research done for this design (sources: the `nfsserve` 0.11.0 source, Apple's open-source
NFS client and XNU, AgentFS and hf-mount source, nfs(5)):

- **`nfsserve`** (now `huggingface/nfsserve`, 0.11.0, about 4,800 lines, last code change
  April 2026, maintenance unanswered in its issue tracker). One TCP port serves NFS, MOUNT
  and the portmapper, and port 0 works. Each request runs as its own task, so two `WRITE`s
  to one file can finish out of order. `WRITE` always answers `FILE_SYNC`. `COMMIT`, `LINK`
  and `MKNOD` are not implemented (RPC `PROC_UNAVAIL`). `READDIRPLUS` returns attributes and
  a handle per entry, and uses the file id as the cookie. A file handle is 16 bytes: the
  server's start time and the file id, so every handle is stale after a restart. `CREATE`
  passes `UNCHECKED` and `GUARDED` to the same `create` call.
- **A paging bug:** `READDIR` (not `READDIRPLUS`) ignores the client's cookie, so every page
  starts from the first entry; a large folder lists names twice or loops. Linux uses plain
  `READDIR` for parts of some listings. Fix pull requests upstream are open and unmerged;
  AgentFS's copy has the same bug.
- **Retransmits:** a request whose id was seen in the last 60 s gets no reply of its own.
  While the first copy is still running, its late reply carries the same id and answers the
  client's retransmit, so a slow answer is fine within the client's major timeout. This
  holds on one TCP connection only: after a reconnect, a retransmitted `RENAME`, `REMOVE` or
  `CREATE` runs a second time and fails (`ENOENT`, `EEXIST`). On loopback a reconnect is
  rare; it is a stated limitation.
- **macOS, non-root:** XNU lets a non-root user mount onto a folder that user owns (and
  adds `nosuid,nodev`), and lets that user unmount it. The client asks for a reserved source
  port only with `resvport`, which is off by default; `nfsserve` checks no source port.
  AgentFS, hf-mount and several projects' hosted macOS CI jobs mount `127.0.0.1` without
  `sudo`. This is a reading of sources and other projects' CI, not our own run; see
  "Testing".
- **macOS trap:** access to a network volume, even on loopback, can wait for a privacy
  approval. A terminal app without it can hang on the first access; a process started by
  launchd fails with `EPERM`. Reported not to fire for a mount point the caller owns (one
  source, not Apple).
- **macOS `._*` files:** the NFSv3 client has no extended attributes, so macOS writes a
  `._name` file beside each file that gets one (for example `com.apple.provenance`). No mount
  option stops it. Hence decision 5.
- **macOS creates:** every create that is not `O_EXCL` is sent as `UNCHECKED`, which on an
  existing name must open that file, not replace it.
- **Write-back:** the clients send dirty pages before `close()` returns, and also while a
  file stays open (macOS when a `wsize` buffer fills, Linux on its write-back timer).
- **Deleting an open file:** neither client sends `REMOVE` for a file that a descriptor on
  the same client still has open. It renames the file to `.nfs<hex>` in the same folder and
  removes that name at the last close.
- **Locks:** `nfsserve` has no lock manager. macOS needs `locallocks` (`nolocks` makes
  `flock` fail with `ENOTSUP`; AgentFS and hf-mount switched for that reason); Linux needs
  `nolock`.
- **Linux:** `mount -t nfs` needs `CAP_SYS_ADMIN` in the first user namespace (no rootless
  NFS mounts), the `nfs` kernel module and, normally, the `mount.nfs` helper (`nfs-common`).
  `127.0.0.1` is the mounting process's own network namespace, so the server and the mount
  run in the same container. nfs(5) says a `soft` mount backs `timeo` off linearly on TCP,
  which would read as 60 + 120 + 180 s with `timeo=600,retrans=2`; the proof measured 180 s
  for a dead server.
- **A dead loopback server** does not answer `ENOTCONN`: the port is gone and the client
  retries, so a `stat` of the mount point hangs until the soft timeout.
- **RustFS** publishes a macOS build (`rustfs-macos-aarch64-v1.0.4.zip`, with `SHA256SUMS`),
  the same version the e2e stack uses.

macOS smoke (2026-11-20), the first hosted run on `macos-latest` (arm64): the binaries build;
`mindmount mount ~/mnt --backend nfs` mounts as the runner user with no `sudo`; write, read
back, `git init/add/commit/status`, a `.DS_Store` kept off the server and Ctrl-C all pass. A
killed mount process makes a `stat` of its mount point fail after 10.6 s with `ETIMEDOUT`.

Proof (2026-11-19), Linux, in Docker on a 2-vCPU host (kernel 7.0), with the vendored crate's
`mirrorfs` example serving a folder on its fixed port 11111:

- **Mount:** `mount -t nfs -o vers=3,tcp,port=11111,mountport=11111,nolock,noacl,soft,timeo=600,retrans=2,actimeo=1,rsize=1048576,wsize=1048576 127.0.0.1:/ /mnt/proof`
  in a container started with `--cap-add SYS_ADMIN --security-opt apparmor:unconfined`, the
  FUSE sidecars' set; `--privileged` is not needed. The host's `nfs` module was not loaded;
  the container's mount loaded it on demand. Exit 0 in 0.2 s.
- **Listing a folder of 3,000 files:** unpatched, `ls -a` looped (5,493 names on a second
  try, duplicates) until the kernel killed it for memory after 25.5 s: the `READDIR` paging
  bug. With the one-line patch (the `READDIR` handler passes the client's cookie to
  `readdir`, as `READDIRPLUS` does), `ls -a` exits 0 in 0.1 s with 3,000 names and no
  duplicates. `.` and `..` are not listed: the demo's `readdir` returns only the folder's
  children, and the Linux client does not add them; the real backend lists them as the core
  gives them (see "Listings"). The patch is the one change made before the crate's rework.
- **git:** `git clone https://github.com/git/git-scm.com` (40,367 files, 308 MB of `.git`)
  exit 0 in 264 s; `git status` clean (17 s); edit, `git add` (0.1 s), `git commit` (13 s),
  `git status` clean (26 s), `git fsck` exit 0 (14 s).
- **Editor-style save:** write `notes.md`, write `.notes.md.tmp`, `fsync`, `os.replace` it
  over `notes.md`, read back: equal, exit 0 in 0.04 s; the served folder holds the new bytes
  and no temp file.
- **npm:** `npm init -y && npm install express typescript` from the registry: 67 packages,
  exit 0 in 6.2 s; `node -e "require('express')"` exit 0; `npx tsc --version` prints
  `Version 7.0.2`.
- **Dead server:** `mirrorfs` killed with `SIGKILL` and the mount left in place: `stat
  /mnt/proof` fails with `Input/output error` (`EIO`) after 180.5 s; `umount -l` then exit 0.
  A server that keeps its port open but stops answering was not measured.
- **macOS, from sources** (Apple's `NFS` at
  [`93733ff`](https://github.com/apple-oss-distributions/NFS/tree/93733ffccece4daee73bf6306b291d1ae69130c0),
  tag `NFS-343.100.5`; XNU at
  [`f6217f8`](https://github.com/apple-oss-distributions/xnu/tree/f6217f891ac0bb64f3d375211650a4c1ff8ca1ea)):
  a non-root user can mount onto a folder that user owns. `bsd/vfs/vfs_syscalls.c`
  `prepare_coveredvp` refuses with `EPERM` only when the caller is neither root nor the
  folder's owner; `mount_common` adds `MNT_NOSUID | MNT_NODEV` for non-root callers and
  records the caller as the mount's owner (`f_owner`); no other root check applies to a
  network file system. `safedounmount` lets root or that owner unmount. In the NFS client,
  `kext/nfs_vfsops.c` `mountnfs` checks the reserved-port privilege only when `resvport` is
  set, and the kernel's defaults set only `rdirplus` and `noacl`; `mount_nfs/mount_nfs.c`
  sets `resvport` only for `-P` or `-o resvport` and itself needs root only for
  `configupdate`; `mount_nfs.8` says root is required to mount with `resvport`. So `sudo` is
  not needed and `noresvport` is not needed either, unless `/etc/nfs.conf` sets `resvport`
  in `nfs.client.mount.options`: `mount_nfs` reads that file first, so an explicit
  `noresvport` would override it. Not run on a Mac: the first `macos-smoke` run confirms it.

## Approaches

The mechanism is the owner's (decision 2). The open choice was how the NFS server meets the
core, whose API is handle-based (`open`, `write`, `flush`, `release` on a file handle),
while NFSv3 has no open and no close.

- **An adapter over the existing core, with made-up open handles** (chosen). The NFS
  backend opens a core handle when a file is first written or read and closes it when the
  file goes quiet. Every rule of the core (group commit, base ETags, deltas, the change
  feed, rejected names, the status folder) applies unchanged, and both backends share one
  tested core.
- **A second, stateless API on the core** (rejected): a save per `WRITE` reply or a
  `save(ino)` entry point that bypasses handles. It splits the write rules into two paths,
  and a save per `WRITE` uploads a file many times.
- **A separate NFS-only mount** (rejected): a second implementation of caching and saves.

## Design

### Layout

| Where | What |
|---|---|
| `crates/mindmount-nfs/` | The vendored `nfsserve`, renamed `mindmount-nfs`, a workspace crate (see "Vendoring") |
| `crates/mindmount-mount/src/nfs/` | The NFS backend: the adapter (`NFSFileSystem` over `MountCore`), its sessions and listings, the mount options and the runner. Built on Linux and macOS (`cfg(unix)`) |
| `crates/mindmount-mount/src/core/` | Local-only names (below); nothing else changes in behaviour |
| `crates/mindmount-mount/src/adapter.rs`, `runner.rs` | The FUSE backend, unchanged, Linux only |
| `crates/mindmount-cli` | `--backend`; depends on `mindmount-mount` on every Unix target, not only Linux |

The CLI dependency check (no `mindmount-server`, `sqlx` or `aws-sdk-s3` in the CLI's tree)
stays as it is; `mindmount-nfs` depends on none of them.

### Vendoring

- `crates/mindmount-nfs/` holds `nfsserve` 0.11.0's source, package name `mindmount-nfs`,
  with upstream's `LICENSE` file kept verbatim (BSD-3-Clause, "Copyright (c) 2023, XetData"
  and "Copyright (c) 2025, Hugging Face"). A short `VENDORED.md` names the upstream
  repository and commit, nothing more: git history records our changes.
- It lands in two commits: the verbatim copy (less `Cargo.toml`'s `authors` line, which holds
  email addresses; `VENDORED.md` says so), then our changes. `git diff` against the first
  commit shows everything we changed, which is the base for porting an upstream fix by hand.
- It is ours from the second commit: workspace lints on, fixed rather than allowed (a
  targeted `#[allow]` with its reason only where a cast is provably safe), its tests run with
  the workspace. Code we do not use is deleted. The `mirrorfs` demo stays only while the
  proof or a test uses it.
- Our changes:
  - **`READDIR` and `READDIRPLUS` paging:** both pass the client's cookie and cookie
    verifier to the file system, which chooses both (see "Listings"). This also fixes the
    `READDIR` bug.
  - **`LINK` and `MKNOD`** answer `NFS3ERR_PERM`, as FUSE answers `EPERM`, instead of RPC
    `PROC_UNAVAIL` (an `EIO` and log lines on the client).
  - **A shutdown** for the listener (upstream's `handle_forever` never returns).
  - Others only as the work needs them, each a reviewed change in this repo.

### The command

```
mindmount mount <mountpoint> [--backend fuse|nfs] [all existing flags]
```

- `--backend` defaults to `fuse` on Linux and `nfs` on macOS. On macOS `--backend fuse`
  exits 1 with "the FUSE backend is Linux only; macOS uses --backend nfs". The FUSE code is
  not compiled on macOS.
- Every existing flag and setting means the same on both backends, except those listed
  under "What differs on NFS".
- `--cache-dir` defaults to `/var/cache/mindmount` on Linux and to
  `~/Library/Caches/mindmount` on macOS (a non-root user cannot write `/var/cache`).
- On macOS the mount point must be a folder the user owns (the kernel refuses others); the
  command checks this first and says so. No `sudo` is needed. On Linux `--backend nfs` must
  run as root (or with `CAP_SYS_ADMIN`) with `mount.nfs` installed; without them the command
  says which is missing.
- It runs in the foreground. Ctrl-C (SIGINT), SIGTERM or `umount <dir>` stops it.

### The runner

**What is at the mount point** is decided from the mount table only, never by touching the
mount point (a `stat` of a dead loopback mount hangs): `getmntinfo` with `MNT_NOWAIT` on
macOS, `/proc/self/mountinfo` on Linux. One function answers "is this an NFS mount from
`127.0.0.1`, and on which port?"; it serves both the start-up check and the "still mounted"
check. macOS's mount table carries no mount options, so the server exports
`/mindmount-<port>` (upstream's `with_export_name`) and the mount source
`127.0.0.1:/mindmount-<port>` names the port on both systems.

1. **Start-up.** Nothing mounted: go on. An NFS mount from `127.0.0.1` whose port does not
   accept a connection: a stale mount of a dead process; unmount it (`umount -f` on macOS,
   `umount -l` on Linux) and go on. One whose port answers: refuse, "already mounted". Any
   other mount (someone's NFS or SMB share, a FUSE mount): refuse and say what is there.
2. Raises the soft open-files limit to the hard one (on macOS capped at
   `kern.maxfilesperproc`, or `OPEN_MAX` when that cannot be read) and logs it: every
   session keeps a file open for the idle time, and macOS starts a process with 256, which
   `git clone` or a parallel `grep` passes within a second. Builds the `MountCore` with the
   existing no-op kernel notifier (NFS has no push invalidation: the client's attribute
   cache expires on its own), starts the change feed, and binds the NFS server to
   `127.0.0.1:0`. A failed `accept` is logged and tried again with a doubling wait (capped
   at 1 s); it never stops the listener.
3. Runs `/sbin/mount_nfs` (macOS) or `mount -t nfs` (Linux) on `127.0.0.1:/mindmount-<port>`
   with the options below, once the server is listening.
4. Waits for a signal, or for the mount to leave the mount table (checked once a second; an
   `umount` does not always send the MOUNT protocol's `UMNT`), or for the server to end on
   its own. The last is logged as an error and shuts down as a signal does; the process then
   exits with status 1.
5. **Shutdown,** in this order, the server serving throughout:
   1. On a signal, unmount: `umount -l` on Linux (lazy, as the FUSE runner detaches);
      `umount` on macOS. Unmounting makes the client send its dirty pages, so `WRITE`s may
      still arrive and are taken. A macOS `umount` of a busy mount fails with `EBUSY`: the
      runner logs "the mount is in use; close the programs using it, or press Ctrl-C again"
      and keeps serving. After an external `umount`, this step is already done.
   2. Close every write session (a save each) within the existing flush deadline (20 s),
      through the core's shutdown, as the FUSE runner's save pass. Waiting for an idle
      close already under way counts against that deadline.
   3. A late pass for sessions opened by `WRITE`s that arrived during the save pass, within
      what is left of the budget, as on FUSE.
   4. Stop the feed and the server.

   A second signal at any point forces exit with status 1 and logs the unsaved count, as on
   Linux. On macOS it first runs `umount -f` with a 5 s limit (it can hang), so no dead
   mount is left behind (on Linux `umount -l`, if no unmount ran yet); the client's unsent pages are lost, and the log says so. The order
   has runner unit tests with fakes, as `runner.rs` has.

### Mount options

One function builds them, with unit tests:

- `vers=3,tcp,port=P,mountport=P` with `P` the server's own port;
- `soft,timeo=600,retrans=2`: 60 s per try. A slow answer (a save inside a `RENAME`, a batch
  waiting 60 s per try, a large upload) is fine as long as it ends within the client's major
  timeout: its reply answers the retransmit. Past that the program gets `EIO` while the core
  finishes the work. A dead mount process makes programs fail after about 3 minutes on
  Linux and after 10.6 s on macOS (`ETIMEDOUT`; both measured, see "Evidence"). The doc
  comment states the rule: long enough that ordinary slow answers never become an NFS
  timeout, short enough that a dead mount ends;
- `actimeo=` the attribute TTL (`attr_ttl_ms`) rounded up to whole seconds (1 s by default);
- `rsize=1048576,wsize=1048576`;
- `ro` (Linux) or `rdonly` (macOS) with `--read-only`;
- macOS: `locallocks`; Linux: `nolock,noacl`.

No `nobrowse`: the mount shows in Finder like any volume. `rdirplus` is the default on both
clients and stays.

### The adapter

`NFSFileSystem` over `MountCore`. NFS file ids are the core's inode numbers, which are never
reused during a mount. A file id whose inode is gone or orphaned (a removed local folder, a
path that changed kind, a deleted file) answers `NFS3ERR_STALE`, except the orphan of a
deleted-but-open file (below). Calls map one to one where the core has the same operation:
`lookup`, `getattr`, `mkdir`, `remove` → `unlink` or `rmdir` by kind, `rename`, `readlink`,
`fsstat` (upstream's fixed answer is close to the core's synthetic `statfs`; it stays).
`SYMLINK`, `LINK` and `MKNOD` answer `NFS3ERR_PERM`, as FUSE answers `EPERM`. `SETATTR` acts
on the size only, as on FUSE; mode, owner and times are accepted and not stored, so git's
`0444` object files write normally. The folder `getattr`s that the `CREATE`, `REMOVE` and
`RENAME` handlers make before and after the change come from the core's records, with no
request while they are fresh. Errors map from the core's `Errno` to the nearest `nfsstat3`
through one table, tested.

**`CREATE`.**

- `EXCLUSIVE`: the core's `create` with `O_EXCL` (so the immediate-claim list works as on
  Linux); an existing name is `NFS3ERR_EXIST`.
- `UNCHECKED` and `GUARDED`: the adapter looks the name up first. A missing name goes to the
  core's `create`. An existing file under `GUARDED` is `NFS3ERR_EXIST`; under `UNCHECKED` it
  opens for writing (the file's write session, below), cut to 0 only when the request's
  attributes set the size to 0. An existing folder is `NFS3ERR_EXIST`.

**Write sessions.** NFSv3 has no open or close. The backend keeps at most one core write
handle per file, opened write-only, as a small state machine under a per-file lock. Write-only
matters: the core makes a readable open take the current server version as the base of the
next save, while a write-only open keeps the version this mount last served
(`core/write/open.rs`), so a partial write over another mount's newer save is refused
(`ESTALE`) rather than overwriting it.

- **open:** the first `CREATE`, `WRITE` or `SETATTR(size)` of a file opens one (`create`,
  or `open` for writing). If the file has a read session, it is closed first; the next
  `READ` opens a read session while the write state exists, which the core serves from the
  buffer (read your own writes).
- Each `WRITE` goes to the core's `write` on that handle. The idle timer counts from the
  moment the last in-flight `WRITE` or `SETATTR(size)` of the file **finished**, not from
  when one arrived, since requests run concurrently.
- **Idle close:** when nothing has reached the file for `nfs_save_idle_ms` (default
  1,000 ms, a new setting), the session moves to **closing** and runs the core's `flush`
  then `release`: one save, through group commit, exactly as a `close` on Linux. A `WRITE`
  that arrives while a session is closing waits for the close to finish, then opens a new
  session. The rule, in the doc comment: a file is saved when no `WRITE` has reached it for
  the idle time; a writer slower than the client's write-back (about one 1 MiB buffer per
  second on macOS) makes one version per gap, which the Mac page states.
- **`RENAME`:** the source's session is closed first (save, then rename), so
  `write tmp; rename tmp target` (editor saves, git's `index.lock` → `index`) saves the
  content and then renames, in the same order as on Linux. A replaced target's session is
  released without a save, as a replaced open file is on Linux (its inode becomes an
  orphan). A folder rename closes the sessions below it first.
- **`REMOVE`:** the core's `unlink` first, then the session is released; the core discards
  an unlinked file's buffer, as for `rm` of an open file on Linux. No save.
- **Errors:** a save refused at an idle close has no program to tell; it goes to
  `/.mindmount/errors` (and the log), as a queued save does on Linux. A file's kept error
  is not passed to a later session.
- **Shutdown** closes every session (see "The runner").
- The code has one place where a session decides to save, so a size limit (save when the
  bytes written since the last save reach a cap) is one setting plus one check if the owner
  wants it (see "Needs the owner's call").

**Read sessions.** A core read handle holds more than a file id: `open` checks the file's
record (sometimes a request), pins a large file's version and keeps the sequential and
read-ahead state (`core/read.rs`). So a `READ` uses a read handle kept per file, closed after
the same idle time, rather than one open per `READ`. A read session is valid only for the
version it opened: each `READ` compares the session's ETag with the file's current record
(the core's cached record: no request unless that record has expired, as on FUSE) and
reopens on a change, so the client never gets old bytes under new attributes. A session
that reads a write buffer (a file being written, a new file whose save is still queued, the
orphan of a deleted-but-open file) has no server version to compare and is not checked. Virtual files
(`/.mindmount/status`, `errors`) take no session: their text is rendered at `GETATTR` (the
client asks for attributes at each open) and `READ`s serve that rendering, so the size and
the bytes agree.

**Listings.** `READDIR` and `READDIRPLUS` page a snapshot of the folder taken by the core's
`opendir` at cookie 0. The cookie is the entry's offset in the snapshot, as FUSE pages it,
and the cookie verifier names the snapshot, so two listings of one folder at once (Finder
and `ls`) do not mix. A snapshot is dropped at a call at or past its end (the last page
may be cut short, so the call that sent it cannot know) or after the idle time. A cookie whose snapshot is gone takes a fresh snapshot and continues at that offset,
as a listing of a changing folder does. `.` and `..` stay in the listing as the core gives
them (offsets as cookies make a shared file id harmless). The snapshot is the core's listing, with
the same 1 s freshness and feed trust as on FUSE.

**What the client caches.** The NFS client keeps attributes and names for `actimeo` (1 s)
and checks a file's change time at open before using its cached pages (close-to-open). It
drops a folder's names, its "not found" answers and its listing only when the folder's
modification time changes (the Linux e2e found a name missed once never showing). So a
folder's NFS time is a change time the core keeps:
- While the feed vouches for the folder (it is confirmed, its connection's last cursor is
  fresh, and one freshness window has passed since its trust cursor, so no answer from
  before the cursor is still valid), the folder answers with the later of its own time
  (which this mount's create, unlink, rename and `mkdir` move), the last change of its
  names the core saw (a record that appears, vanishes or becomes another entry, from a
  lookup, a listing or a feed line; a feed line the core could not apply; a relist), and
  when it first answered under the current run of its trust. A run starts again with every
  new trust cursor (a new subscription, a `start_over`, a use after `not_visible`) and
  after a lapse: changes in the gap may have arrived as no line, so the client must see a
  new time. The time then stays put while nothing changes, so `tar`, `make`, `find -newer`,
  polling watchers and git's untracked cache see no change that did not happen.
- Otherwise (the folder's first use, a folder idle past the feed's 20 s, the feed down, the
  folder not confirmed yet) a change elsewhere may not reach the core, so the folder answers
  with the current whole second: each check after `actimeo` sees a change and the client
  asks again. GNU `tar` of such a tree can report "file changed as we read it"; the macOS
  page says so.
- A folder never answers a time earlier than its last one (kept by file id), so it does not
  go back after a lapse or a rename.

The status folder keeps its own time. FUSE is unchanged: its entries expire by TTL. The
core's kernel notifications have nothing to call on NFS; the feed still keeps the core's
own caches fresh and saves requests. A change made elsewhere shows within the feed's delay
plus the client's attribute cache time; the e2e measures it and the Mac page states the
number.

### Deleting an open file

A `RENAME` whose target name has the clients' silly-rename form is the client deleting an
open file: Linux `.nfs` followed by hex digits, macOS `.nfs.` followed by hex groups (the
exact patterns in one tested function). The core cannot open an orphan, so the backend first
makes sure the file has a write session (opened write-only on the existing file, saving
nothing) and keeps any read session it has; then it runs the core's `unlink` of the source:
the inode becomes an orphan, a delete is queued, exactly as `rm` of an open file on FUSE.
Those sessions get no idle close, and the backend keeps answering the file id, until the
client's `REMOVE` of the `.nfs` name, which releases them (the core discards the buffer) and
answers OK. Nothing of a
deleted-but-open file reaches the server, the feed or history, and a crash leaves nothing
behind. A user who renames a file to such a name with `mv` gets it deleted: NFS clients
reserve those names, and the Mac page says so.

### Local-only names

In the core, so it is the same for both backends; with the empty default on `fuse` nothing
changes there.

- Setting: `local_only_names` (globs per name, like `rejected_names`). Default on `nfs`:
  `.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`,
  `.apdisk`, `.VolumeIcon.icns`. Default on `fuse`: empty.
- A new entry whose name matches, or that is below a matching folder, is kept locally:
  an inode with its own origin (a new `Origin` variant, distinct from the core's
  existing local folders and pending creates). A file's content is a plain file
  `local/<ino>` in the mount's own work folder; a folder has no content on disk. The inode
  table is the only place its path lives, so a rename of a folder above it made on this mount
  carries it with no file moved. The feed has no move line: a folder renamed elsewhere
  arrives as the old folder gone and a new entry, so its local-only entries are dropped, as
  for a removal (the Mac page says Finder data of such a folder is lost).
- Read, write, truncate, rename within the local-only side and delete work locally. These entries
  appear in their folder's listings on this mount only. They make no request, never
  enter the queue, and the feed never touches them. A lookup of a local-only name that has no
  local entry still asks the server (a server entry with that name may exist), unless the
  folder is trusted by the feed.
- Lifetime: the mount's life. The work folder, and so every entry with a local-only name, is removed on
  a clean exit and swept after a crash, as today. Finder tags and other `._*` data are lost
  on unmount; the Mac page says so.
- A rename across the boundary (`._a` → `a`, `a` → `.Trashes/a`) returns `EXDEV`, so `mv`
  and Finder copy, then delete.
- `rmdir` of a folder that holds entries with local-only names is `ENOTEMPTY`, as for any entry
  (`rm -r` removes them first). A folder removed elsewhere (seen through the feed or a
  fresh listing) drops those local entries with it.
- **A server entry with a local-only name** (an API user, or a Linux mount, stored a
  `.DS_Store`) stays visible and readable, and can be deleted (an ordinary server delete).
  It is never written: write, truncate, and a rename into or out of it return `EPERM`. A
  local entry is never created over it. When such a server entry appears where a local
  entry of the same name exists, the server entry wins and the local one is dropped.
- `rejected_names` keeps its meaning; a name matching both lists is rejected. Local-only
  names never bypass the status folder (`/.mindmount` stays read-only) or `--read-only`
  (`EROFS`).

### What differs on NFS

These go in the Mac page (`docs/guide/macos.md`), with measured numbers where they apply:

- Saves happen when the file has had no `WRITE` for 1 s, not at `close`. `close()` and
  `fsync()` never report a save error (the client sends no `COMMIT`); a refused save shows
  only in `/.mindmount/errors`. A writer slower than about 1 MiB/s, or one that pauses for
  more than 1 s, makes one version per gap.
- Freshness: a change made elsewhere shows within about 1 s plus the attribute cache time
  (measured, stated on the page).
- No extended attributes: macOS keeps them in `._*` files, which stay local and are lost at
  unmount.
- Names of the form `.nfs<hex>` are the client's: renaming a file to one deletes it.
- A dead mount process makes programs fail with `EIO` after about 3 minutes on Linux
  (measured); a wedged one that keeps its port open was not measured, and the macOS number
  comes from its smoke run. Stop the mount with Ctrl-C or `umount`. The same wait hits
  programs still inside the mount after it was stopped: on FUSE they get `ENOTCONN` at once.
- `negative_ttl_ms` has no NFS counterpart: the client caches "not found" for `actimeo`.
  `--uid`/`--gid` show as numbers on the Mac when no such local user exists.
- Strict POSIX conformance (pjdfstest ctime, modes, ownership) does not match FUSE; there is
  no pass list for NFS.
- File names are passed as the client sends them. macOS may send decomposed Unicode (NFD)
  where Linux tools send composed (NFC), so `café` made on a Mac and on Linux can be two
  names. Not normalised in this work.
- macOS's network-volume privacy approval: if the first `ls` hangs, give the terminal app
  Full Disk Access.

The same as on Linux, and said so: locks are local to the machine (`locallocks`, as FUSE's
`flock` is), symlinks cannot be created, and `npm install` needs `--no-bin-links`. An npm
install that unpacks a package with a `.cache` (or another default-rejected) folder needs the
`rejected_names` the benchmark uses (`docker/mount-bench/mount.toml`).

### Settings

| Setting (`--config` TOML) | Default | Backend |
|---|---|---|
| `local_only_names` | the macOS names above on `nfs`, empty on `fuse` | both |
| `nfs_save_idle_ms` | 1000 (above 0) | `nfs` |

`attr_ttl_ms` also sets the NFS client's `actimeo` (rounded up to whole seconds).

### Docs

- `docs/guide/macos.md`: one Mac page (build from source, mount, stop, what differs, the
  privacy approval, `.DS_Store` and `._*`, npm's flags).
- `docs/guide/mount.md`: `--backend`, the two settings, the macOS cache folder default.
- The mount spec (`docs/specs/2026-10-24-mindmount-mount-design.md`): "Non-goals" no longer
  says Linux only; a short "NFS backend" section points here.
- `docs/glossary.md`, new terms: **backend** (how the mount reaches the kernel: `fuse` or
  `nfs`), **local-only name** (a name whose entries are kept in the mount's own folder
  and never sent to the server), **write session** and
  **read session** (the NFS backend's made-up open handles). Changed entries: **Mount** (no
  longer Linux only), **Save** and **Dirty file** (on `nfs` a save happens after the idle
  time, not at `close`).
- `README.md` front page: macOS is mentioned where Linux is.

## Testing

- **Proof (first, decision 8):** the vendored crate's demo serves a fixed folder in a Linux
  container (`cap_add: SYS_ADMIN`, `nfs-common`, the server and the mount in one container),
  mounted with `mount -t nfs` and the options above. In it: `git clone` of a real repository,
  `git status`, an editor-style save (write a temp file, `fsync`, rename over the target,
  read back), `npm install` of a real package set from the registry. It measures the time to
  `EIO` after the server process is killed. Plus a written check, from Apple's and XNU's
  sources, of non-root `mount_nfs` on macOS and whether `noresvport` or `sudo` is needed. If
  the owner allows a proof branch to be pushed, the demo also runs once on a hosted macOS
  runner (manual dispatch, non-root `mount_nfs`, `ls`, write, read, time to `EIO`);
  otherwise the source check stands, the first `macos-smoke` run confirms it, and a failure
  there goes back to the owner. The results go into this spec's "Evidence". If any part
  fails, the work stops and the owner re-scopes. The demo creates symlinks and takes every
  name, so the proof cannot show the mount's own limits (npm's `.bin` links, rejected names);
  the e2e on the real backend does. Save timing (decision 4) cannot be judged on the demo
  either; the first e2e run reports it.
- **Core tests** (`crates/mindmount-mount/tests/it/`), the NFS adapter driven in-process
  through its `NFSFileSystem` methods against the test server, with no kernel:
  - writes: idle save (one save per quiet writer, through group commit); a `WRITE` during an
    idle close (no data lost, a second save); save before `RENAME`; `RENAME` over a file with
    a session (the target's buffer is not uploaded); `REMOVE` with a session (nothing
    uploaded); shutdown saves; a partial write over another mount's newer save is refused
    (`ESTALE`); `EXCLUSIVE`, `GUARDED` and `UNCHECKED` creates of new and existing names;
  - reads: a read session after a change through the API returns the new bytes; read, then
    write, then read returns the written bytes; the status file's size matches its bytes;
  - deleting an open file: rename to `.nfs*`, more writes, `REMOVE`: nothing reaches the
    server, and the file id answers until the `REMOVE`;
  - listings: a folder larger than one page is complete with no duplicates; two listings at
    once; a cookie after its snapshot expired; a cookie after its entry was deleted;
  - local-only names: create, read, list, rename within and across the boundary, a folder
    rename above them, `rmdir`, a server entry with such a name (read, delete, write
    refused), a server entry appearing over a local-only one, `--read-only`, removal at exit;
  - stale file ids; the `Errno` table; the mount options builder; the runner's shutdown
    order and mount-table checks, with fakes.
- **Vendored crate tests:** paging with the cookie and verifier (a listing larger than one
  reply is complete and has no duplicates); `LINK` and `MKNOD` answer `NFS3ERR_PERM`.
- **Linux e2e (the merge gate, decision 7):** one more sidecar, `mount-nfs`, in
  `docker/mount-e2e/`, from a new `Dockerfile` stage (the `mount` stage plus `nfs-common`;
  the shipped `mount` image does not change), `--backend nfs`, `cap_add: SYS_ADMIN` like the
  FUSE sidecars (`privileged` only if `mount -t nfs` is shown to need it, with the reason in
  the compose file), propagated to the runner as the FUSE mounts are. Its `--config` takes
  the benchmark's `rejected_names` (`docker/mount-bench/mount.toml`: packages ship folders
  such as `.cache`). One new file `test_nfs.py` with the decision-3 workloads only: `ls`,
  `cat`, `grep -r`, `find -name`, create, edit, rename, delete, an editor-style save,
  `git clone` from a local bare repository plus `git status`, edit, `git add`, `git commit`
  checked through the API, `npm install` with the benchmark's flags
  (`--offline --no-bin-links --ignore-scripts`, its pinned lockfile and its npm cache filled
  when the runner image is built), a change made through the API shown on the mount (the
  measured delay printed; only a generous ceiling asserted), the local-only names
  (`.DS_Store`, `._x`, `.Trashes/x` readable on the mount, absent on the server), and a
  rate-limited writer (`pv -L`) whose versions per file are printed for the owner. The
  existing FUSE tests stay as they are. Same `run.sh`, same CI job.
- **macOS smoke (flagged extra, decision 7):** a `macos-smoke` CI job on `macos-latest`, on
  push to `main`, on manual dispatch, and on pull requests that touch the source of the
  crates the macOS binary builds from (`crates/mindmount-nfs/`, `crates/mindmount-mount/`,
  `crates/mindmount-cli/`, `crates/mindmount-client/`, `crates/mindmount-proto/`), any
  crate's `Cargo.toml`, `Cargo.lock` or the workflow (so a macOS compile break shows before merge
  where it is likely; a cross build from Linux cannot check it, because `aws-lc-sys` needs a
  macOS C toolchain). It builds `mindmount` and `mindmount-server`, starts Postgres from
  Homebrew and RustFS's pinned macOS binary (checked against `SHA256SUMS`), runs the server
  in open mode, mounts with `--backend nfs` as the runner user, then: write, read back,
  `git init/add/commit/status`, a `.DS_Store` stays off the server, Ctrl-C (bounded at
  60 s), check unmounted. Last, it mounts a second folder, kills that mount process with
  `kill -9` and prints the seconds until a `stat` of the mount point fails (up to 900 s;
  the job fails only if it never does), then `umount -f`. If `mount_nfs` itself fails the job prints a `::warning::` and passes; any other failure
  fails the job.

## Out of scope

- Release and packaging (Homebrew, signing, notarization): a Mac user builds from source.
- Auto-mount at login (launchd).
- Locks shared between machines, and extended attributes.
- Finder polish and Spotlight search of mount contents.
- A pjdfstest pass list for NFS.
- Agents on a Mac at the Linux bar (full tests and benchmark profiles).
- A server-side ignore list.
- Any promise for `--backend nfs` on Linux beyond the e2e workloads.
- Unicode name normalisation.
- Giving `fsync` its Linux meaning on NFS (a `FILE_SYNC` `WRITE` saving at once): clients
  send `FILE_SYNC` for `O_SYNC` writes but usually not for `fsync`.

## Needs the owner's call

- **No size limit on saves (departs from owner decision 4,** "on an idle time or a size
  limit"). A save in the middle of a write publishes a partial file as a real version: other
  readers and the feed see a cut file, and history keeps it. Idle saves already do this for
  writers slower than about 1 MiB/s; a size limit would add it for every large fast write,
  the common case (a `cp`, an npm tarball). Unsaved bytes live on disk in the mount's own
  folder, not in memory, so a limit protects no memory. The ready alternative: save when
  64 MiB were written since the last save, and the Mac page says a large copy shows partial
  versions while it runs. The code keeps one place for it. The e2e prints versions per file
  for a slow writer as evidence.
- **Long NFS timeouts (decision 6 says "short timeouts, to be measured").** `soft,timeo=600,
  retrans=2`, not AgentFS's `timeo=100,retrans=5`, so a save inside a `RENAME` or a slow
  batch does not turn into `EIO` and a macOS "server not responding" dialog while the core is
  still working. The cost: a dead mount process blocks programs for about 3 minutes on
  Linux before `EIO` (measured; a wedged one was not). macOS fails much sooner: 10.6 s, with
  `ETIMEDOUT`, in the first `macos-smoke` run. The owner picks between the two with these
  numbers.

## Open questions for the plan

- Whether the Linux e2e sidecar needs `privileged` or `cap_add: SYS_ADMIN` is enough, and
  whether the CI runner's kernel loads the `nfs` module on demand inside a container. The
  proof shows it on this box; the first CI run shows it there.
