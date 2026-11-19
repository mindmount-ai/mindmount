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
   NFS client's attribute cache) is measured and stated in the docs, not promised in advance.
4. **Saves:** `nfsserve` has no `COMMIT` and answers every `WRITE` as stable, so the client
   never sends `COMMIT`. The mount decides when to save. The proof shows whether this feels
   right.
5. **macOS junk names** (`.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`,
   `.TemporaryItems`, `.apdisk`, `.VolumeIcon.icns`) are accepted, kept local and never
   uploaded. A new setting `local_only_names` holds the globs; its default follows the
   backend (these names on `nfs`, empty on `fuse`). The server gets no ignore list.
6. **One command:** `mindmount mount <dir> --backend fuse|nfs`. The default is `fuse` on
   Linux and `nfs` on macOS; macOS refuses `fuse` with a clear message. Same settings and
   flags. It runs in the foreground; Ctrl-C or `umount <dir>` stops it. Mount options follow
   AgentFS (`locallocks,vers=3,tcp,port=,mountport=,soft`), measured.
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
  and the portmapper, and port 0 works. `WRITE` always answers `FILE_SYNC`. `COMMIT`, `LINK`
  and `MKNOD` are not implemented. `READDIRPLUS` returns attributes and a handle per entry.
  A file handle is 16 bytes: the server's start time and the file id, so every handle is
  stale after a restart.
- **A paging bug:** `READDIR` (not `READDIRPLUS`) ignores the client's cookie, so every page
  starts from the first entry; a large folder lists names twice or loops. Linux uses plain
  `READDIR` for parts of some listings. Fix pull requests upstream are open and unmerged;
  AgentFS's copy has the same bug. We fix it in our copy.
- **Retransmits:** a request whose id was seen in the last 60 s gets no reply. Harmless
  only while the client's timeout is longer than any answer the server takes (see "Mount
  options").
- **macOS, non-root:** XNU lets a non-root user mount onto a folder that user owns (and
  adds `nosuid,nodev`), and lets that user unmount it. The client asks for a reserved source
  port only with `resvport`, which is off by default; `nfsserve` checks no source port.
  AgentFS, hf-mount and several projects' hosted macOS CI jobs mount `127.0.0.1` without
  `sudo`. The proof confirms this from the sources again and writes it down.
- **macOS trap:** access to a network volume, even on loopback, can wait for a privacy
  approval. A terminal app without it can hang on the first access; a process started by
  launchd fails with `EPERM`. Reported not to fire for a mount point the caller owns (one
  source, not Apple). The Mac page tells the user to grant the terminal Full Disk Access if
  the first `ls` hangs.
- **macOS `._*` files:** the NFSv3 client has no extended attributes, so macOS writes a
  `._name` file beside each file that gets one (for example `com.apple.provenance`). No mount
  option stops it. Hence decision 5.
- **Locks:** `nfsserve` has no lock manager. macOS needs `locallocks` (`nolocks` makes
  `flock` fail with `ENOTSUP`; AgentFS and hf-mount switched for that reason); Linux needs
  `nolock`.
- **Linux:** `mount -t nfs` needs `CAP_SYS_ADMIN` in the first user namespace (no rootless
  NFS mounts), the `nfs` kernel module and, normally, the `mount.nfs` helper (`nfs-common`).
  `127.0.0.1` is the mounting process's own network namespace, so the server and the mount
  run in the same container.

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
| `crates/mindmount-mount/src/nfs/` | The NFS backend: the adapter (`NFSFileSystem` over `MountCore`), its handle sessions, the mount options and the runner. Built on Linux and macOS (`cfg(unix)`) |
| `crates/mindmount-mount/src/core/` | Local-only names (below); nothing else changes |
| `crates/mindmount-mount/src/adapter.rs`, `runner.rs` | The FUSE backend, unchanged, Linux only |
| `crates/mindmount-cli` | `--backend`; depends on `mindmount-mount` on every Unix target, not only Linux |

The CLI dependency check (no `mindmount-server`, `sqlx` or `aws-sdk-s3` in the CLI's tree)
stays as it is; `mindmount-nfs` depends on none of them.

### Vendoring

- `crates/mindmount-nfs/` holds `nfsserve` 0.11.0's source, package name `mindmount-nfs`,
  with upstream's `LICENSE` file kept verbatim (BSD-3-Clause, "Copyright (c) 2023, XetData"
  and "Copyright (c) 2025, Hugging Face"). A short `VENDORED.md` names the upstream
  repository and commit, nothing more: git history records our changes.
- It lands in two commits: the verbatim copy, then our changes. `git diff` against the first
  commit shows everything we changed, which is the base for porting an upstream fix by hand.
- It is ours from the second commit: workspace lints on, fixed rather than allowed (a
  targeted `#[allow]` with its reason only where a cast is provably safe), its tests run with
  the workspace. Code we do not use is deleted. The `mirrorfs` demo stays only while the
  proof or a test uses it.
- Our changes: the `READDIR` cookie fix (pass the cookie to `readdir`, as `READDIRPLUS`
  does); `FSSTAT` answered from the core's `statfs` instead of a hard-coded size; a shutdown
  for the listener (upstream's `handle_forever` never returns). Others only as the work
  needs them, each a reviewed change in this repo.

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

1. Clears a stale mount at the mount point (`umount -f` on macOS, `umount -l` on Linux), as
   the FUSE runner does: a mount left by a dead process answers every call with a stale
   handle.
2. Builds the `MountCore` with a no-op kernel notifier (NFS has no push invalidation: the
   client's attribute cache expires on its own), starts the change feed, and binds the NFS
   server to `127.0.0.1:0`.
3. Runs `/sbin/mount_nfs` (macOS) or `mount -t nfs` (Linux) with the options below, once the
   server is listening.
4. Waits for a signal, or for the mount to disappear: it checks once a second that the mount
   point is still a mount of its own (an `umount` does not always send the MOUNT protocol's
   `UMNT`).
5. On a signal it saves every open write session (below) through the core's existing
   shutdown (flush deadline 20 s), then unmounts. After an external `umount` it saves the
   same way: the sessions' data is still in the buffers. A second signal forces exit, as on
   Linux. Then it stops the feed and the server.

### Mount options

One function builds them, with unit tests:

- `vers=3,tcp,port=P,mountport=P` with `P` the server's own port;
- `soft,retrans=2,timeo=T`, where `T` is derived from the core's own worst-case answer time
  plus a margin (today about 32 s for a metadata request with its retries, so about 60 s).
  The rule, in the function's doc comment: longer than any answer the core can take, so a
  program gets the core's error code, never an NFS timeout, while the process lives. A dead
  mount process makes programs fail with `EIO` after about two minutes;
- `actimeo=` the attribute TTL (`attr_ttl_ms`) rounded up to whole seconds (1 s by default);
- `rsize=1048576,wsize=1048576`;
- macOS: `locallocks`; Linux: `nolock,noacl`.

No `nobrowse`: the mount shows in Finder like any volume. `rdirplus` is the default on both
clients and stays.

### The adapter

`NFSFileSystem` over `MountCore`. NFS file ids are the core's inode numbers: the core never
reuses or forgets one during a mount, which is what NFS needs. Calls map one to one where
the core has the same operation (`lookup`, `getattr`, `mkdir`, `remove` → `unlink` or `rmdir`
by kind, `rename`, `symlink` → `EPERM` as on FUSE, `readlink`, `fsstat` → `statfs`).
`SETATTR` acts on the size only, as on FUSE; mode, owner and times are accepted and not
stored, so git's `0444` object files write normally. Errors map from the core's `Errno` to
the nearest `nfsstat3`.

**Write sessions.** NFSv3 has no open or close. The backend keeps at most one core write
handle per file:

- The first `CREATE`, `WRITE` or `SETATTR(size)` of a file opens one (`create`, or `open`
  for writing). An exclusive `CREATE` keeps its meaning (`O_EXCL`, the immediate-claim list).
- Each `WRITE` goes to the core's `write` on that handle and resets the file's idle timer.
- **Idle close:** when no `WRITE` or `SETATTR(size)` has reached the file for
  `nfs_save_idle_ms` (default 1,000 ms, a new setting), the backend runs the core's `flush`
  then `release`: one save, through group commit, exactly as a `close` on Linux. Its doc
  comment states the rule: a file is saved when its writer goes quiet, as on Linux it is
  saved when its writer closes; the NFS client sends every dirty page before `close()`
  returns, so after the last `WRITE` nothing more is coming.
- **Save before a name changes:** before a `RENAME` or `REMOVE` of a file, or of a folder
  with sessions below it, the backend closes the sessions concerned first (save, then the
  operation). So `write tmp; rename tmp target` (editor saves, git's `index.lock` →
  `index`) saves the content and then renames, in the same order as on Linux.
- **Shutdown** closes every session within the flush deadline (see "The runner").
- The code keeps one place where a session decides to save, so a size limit (save when the
  bytes written since the last save reach a cap) is one setting plus one check if the owner
  wants it (see "Needs the owner's call").

**Read sessions.** A `READ` uses a core read handle kept per file and closed after the same
idle time, so a sequential read keeps the core's read-ahead and does not reopen per call.
A file with a write session is read through its buffer (the core already does this: read
your own writes).

**Listings.** `READDIR` and `READDIRPLUS` page a snapshot of the folder taken by the core's
`opendir` at cookie 0 and kept until the last page is sent or the idle time passes; a later
page finds its place by the cookie (the file id of the last entry sent). The snapshot is the
same listing the core gives FUSE, with the same 1 s freshness and feed trust.

**What the client caches.** The NFS client keeps attributes and names for `actimeo` (1 s)
and checks a file's change time before using its cached pages (close-to-open). The core's
kernel notifications have nothing to call on NFS; the feed still keeps the core's own caches
fresh and saves requests. A change made elsewhere shows within the feed's delay plus the
client's attribute cache time; the e2e measures it and the Mac page states the number.

### Local-only names

In the core, so it is the same for both backends; with the empty default on `fuse` nothing
changes there.

- Setting: `local_only_names` (globs per name, like `rejected_names`). Default on `nfs`:
  `.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`,
  `.apdisk`, `.VolumeIcon.icns`. Default on `fuse`: empty.
- A new entry whose name matches, or that is below a matching folder, is a **local entry**:
  a real file or folder at the same relative path under `local/` in the mount's own work
  folder. Read, write, rename and delete are ordinary file operations on that tree. Inodes
  come from the existing inode table. Local entries appear in their folder's listings on
  this mount only. They make no request, never enter the queue, and the feed never touches
  them.
- Lifetime: the mount's life. The work folder, and so every local entry, is removed on a
  clean exit and swept after a crash, as today. Finder tags and other `._*` data are lost on
  unmount; the Mac page says so.
- A rename across the boundary (`._a` → `a`, `a` → `.Trashes/a`) returns `EXDEV`, so `mv`
  and Finder copy, then delete.
- A **server entry with a local-only name** (an API user, or a Linux mount, stored a
  `.DS_Store`) stays visible and readable, and can be deleted (the delete is an ordinary
  server delete). It is never written: write, truncate, and a rename into or out of it return
  `EPERM`. A local entry is never created over it.
- `rejected_names` keeps its meaning; a name matching both lists is rejected.
- `.nfs*` (below) is not a local-only name.

### Deleting an open file

NFSv3 clients do not send `REMOVE` for a file that a descriptor on the same client still has
open: they rename it to `.nfs<hex>` in the same folder and remove that name at its last
close. The backend passes both through as ordinary operations. Other mounts, API users, the
feed and file history briefly see a `.nfs<hex>` file (one `move`, one `delete`). If the Mac
mount stops before the client's final `REMOVE`, the `.nfs<hex>` file stays on the server
and anyone may delete it. Because of "save before a name changes", a dirty file deleted
while open is saved once before its rename.

### What differs on NFS

These go in the Mac page (`docs/guide/macos.md`), with measured numbers where they apply:

- Saves happen when the writer has been quiet for 1 s, not at `close`. `close()` and
  `fsync()` never report a save error (the client sends no `COMMIT`); a refused save shows
  only in `/.mindmount/errors`, as a queued save does on Linux. A writer that pauses for
  more than 1 s (a slow log) makes one version per pause.
- Freshness: a change made elsewhere shows within about 1 s plus the attribute cache time
  (measured, stated on the page).
- No locks shared between machines (`locallocks`: local to the Mac).
- No extended attributes: macOS keeps them in `._*` files, which stay local and are lost at
  unmount.
- Deleting an open file shows a `.nfs<hex>` file for a short time (above).
- A wedged or dead mount process makes programs fail with `EIO` after about two minutes
  (`soft`); stop it with Ctrl-C or `umount`.
- Strict POSIX conformance (pjdfstest ctime, modes, ownership) does not match FUSE; there is
  no pass list for NFS.
- File names are passed as the client sends them. macOS may send decomposed Unicode (NFD)
  where Linux tools send composed (NFC), so `café` made on a Mac and on Linux can be two
  names. Not normalised in this work.
- macOS's network-volume privacy approval (see "Evidence").

### Settings

| Setting (`--config` TOML) | Default | Backend |
|---|---|---|
| `local_only_names` | the macOS names above on `nfs`, empty on `fuse` | both |
| `nfs_save_idle_ms` | 1000 (above 0) | `nfs` |

`attr_ttl_ms` also sets the NFS client's `actimeo` (rounded up to whole seconds).

### Docs

- `docs/guide/macos.md`: one Mac page (build from source, mount, stop, what differs, the
  privacy approval, `.DS_Store` and `._*`).
- `docs/guide/mount.md`: `--backend`, the two settings, the macOS cache folder default.
- The mount spec (`docs/specs/2026-10-24-mindmount-mount-design.md`): "Non-goals" no longer
  says Linux only; a short "NFS backend" section points here.
- `docs/glossary.md`: **backend** (how the mount reaches the kernel: `fuse` or `nfs`),
  **local-only name** (a name kept in the mount's own folder and never sent to the server),
  **write session** (the NFS backend's made-up open handle on a file being written), and the
  **Mount** entry no longer says Linux only.
- `README.md` front page: macOS is mentioned where Linux is.

## Testing

- **Proof (first, decision 8):** the vendored crate's demo serves a fixed folder in a Linux
  container (`CAP_SYS_ADMIN`, `nfs-common`, the server and the mount in one container),
  mounted with `mount -t nfs` and the options above. In it: `git clone` of a real repository,
  `git status`, an editor-style save (write a temp file, `fsync`, rename over the target, read
  back), `npm install` of a real package set from the registry. Plus a written check, from
  Apple's and XNU's sources, of non-root `mount_nfs` on macOS, and whether `noresvport` or
  `sudo` is needed. The results go into this spec's "Evidence". If any part fails, the work
  stops and the owner re-scopes. Save timing (decision 4) cannot be judged on the demo; the
  first e2e run on the real backend reports it.
- **Core tests** (`crates/mindmount-mount/tests/it/`): local-only names (create, read, list,
  rename across the boundary, a server entry with such a name, cleanup at exit); the NFS
  adapter driven in-process through its `NFSFileSystem` methods against the test server, with
  no kernel: idle save (one save per quiet writer, through group commit), save before rename
  and remove, shutdown saves, exclusive create, read sessions, `READDIR` paging by cookie on a
  folder larger than one page, the mount options builder.
- **Vendored crate tests:** the `READDIR` cookie fix (a listing larger than one reply is
  complete and has no duplicates).
- **Linux e2e (the merge gate, decision 7):** one more sidecar, `mount-nfs`, in
  `docker/mount-e2e/` (`--backend nfs`, `cap_add: SYS_ADMIN` like the FUSE sidecars;
  `privileged` only if `mount -t nfs` is shown to need it, with the reason in the compose
  file), propagated to the runner as the FUSE mounts are. One new file `test_nfs.py` with the
  decision-3 workloads only: `ls`, `cat`, `grep -r`, `find -name`, create, edit, rename,
  delete, an editor-style save, `git clone` from a local bare repository plus `git status`,
  edit, `git add`, `git commit` checked through the API, `npm install --offline` of a pinned
  `package.json` and `package-lock.json` whose npm cache is filled when the runner image is
  built (packages with many small files and a `.bin` link), a change made through the API
  shown on the mount (the measured delay printed; only a generous ceiling asserted), and the
  local-only names (`.DS_Store`, `._x`, `.Trashes/x` readable on the mount, absent on the
  server). The existing FUSE tests stay as they are. Same `run.sh`, same CI job.
- **macOS smoke (flagged extra, decision 7):** a `macos-smoke` CI job on `macos-latest`, on
  push to `main` and manual dispatch only. It builds `mindmount` and `mindmount-server`,
  starts Postgres from Homebrew and a pinned, checksum-checked RustFS macOS binary (or another
  pinned S3 server if RustFS has none), runs the server in open mode, mounts with
  `--backend nfs` as the runner user, then: write, read back, `git init/add/commit/status`, a
  `.DS_Store` stays off the server, Ctrl-C, check unmounted. If `mount_nfs` itself fails the
  job prints a `::warning::` and passes; any other failure fails the job.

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
- Turning `.nfs<hex>` renames into real deletes.

## Needs the owner's call

- **No size limit on saves (departs from owner decision 4,** "an idle time or a size limit").
  A save in the middle of a write publishes a partial file as a real version: other readers
  and the feed see a cut file, and history keeps it. Linux never does that. Unsaved bytes
  live on disk in the mount's own folder, not in memory, so a limit protects no memory. The
  ready alternative: save when 64 MiB were written since the last save, and the Mac page says
  a large copy shows partial versions while it runs. The code keeps one place for it.
- **Long NFS timeouts (reads "short timeouts" in decision 6 as AgentFS's lesson).** `timeo`
  is derived from the core's own bound (about 60 s, `retrans=2`), not set short, so programs
  get the core's precise errors instead of `EIO` and a macOS "server not responding" dialog.
  The cost: a wedged mount process blocks programs for about two minutes. The alternative is
  AgentFS's `timeo=100,retrans=5` (10 s per try).

## Open questions for the plan

- Whether the Linux e2e sidecar needs `privileged` or `cap_add: SYS_ADMIN` is enough, and
  whether the CI runner's kernel loads the `nfs` module on demand inside a container. The
  proof shows it on this box; the first CI run shows it there.
- The exact `nfsstat3` for each `Errno` the core returns (a table in the adapter, tested).
