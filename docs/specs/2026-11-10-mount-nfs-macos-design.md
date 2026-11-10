# macOS NFS mount: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `N0` (spike), `N1` (adapter) (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `N0`: `M0`. `N1`: `N0`, `MT1`, `MT3`.

## Problem

The roadmap's access decision is "the mount: FUSE on Linux, loopback NFS on macOS", and gate
`G1` "Agent speed" is measured "through the mount, on Linux and macOS". Today there is no
macOS mount at all:

- `crates/agent-fs-mount/src/lib.rs` builds `adapter` and `runner` only under
  `cfg(target_os = "linux")`; `fuser` is a Linux-only dependency in its `Cargo.toml`.
- `crates/agent-fs-cli/src/main.rs` gates `agent-fs mount` on
  `all(feature = "mount", target_os = "linux")`.
- The mount spec lists "macOS or Windows mounts" as a non-goal and "macOS support (FUSE-T or
  NFS)" as future work (`2026-10-24-agent-fs-mount-design.md`).

The owner decided the approach: on macOS the mount runs an NFSv3 server inside its own
process on `127.0.0.1` and mounts it with the built-in `/sbin/mount_nfs`. No macFUSE, no
kernel extension, nothing for the user to approve in System Settings. Turso AgentFS does the
same (`cli/src/mount/nfs.rs` in their repository: options
`locallocks,vers=3,tcp,port=P,mountport=P,soft,timeo=10,retrans=2`, a port search from
11111, a vendored copy of `nfsserve`, BSD-3-Clause).

Their implementation is a starting point, not a design to copy. Reading it shows what our
mount cannot accept:

| Their choice (file) | Why it does not fit agent-fs |
|---|---|
| One `tokio::sync::Mutex` around the whole file system (`cli/src/nfs.rs`, `struct AgentNFS`) | Serializes every request. The mount spec's evidence: a single-threaded loop stalled every process for 20 s when the server hung. `MountCore` is concurrent by design. |
| File handle = server start time + 64-bit file id (`nfsserve/vfs.rs`, `fn id_to_fh`, `fn fh_to_id`) | Every handle is `NFS3ERR_STALE` after a restart of the mount process. |
| `WRITE` always answers `FILE_SYNC`; `COMMIT` is not implemented (`nfsserve/nfs_handlers.rs`, the `_ =>` arm answers `PROC_UNAVAIL`) | The client never tells the server when a file is complete. agent-fs saves whole versions, so it needs that signal (mount spec, "When uploads happen"). |
| `EXCLUSIVE` create ignores the verifier; `GUARDED` is a lookup then a create (`fn nfsproc3_create`) | A retransmitted exclusive create fails with `EXIST`; `GUARDED` races. |
| `RMDIR` is dispatched to the `REMOVE` handler | Our core has distinct `unlink` and `rmdir` rules. |
| Port search by binding and dropping probes from 11111 | A race between the probe and the real bind; collisions with other tools on fixed ports. |

Our side also has kernel-facing assumptions that NFS does not provide:

- **No open or close.** NFSv3 is stateless. The core's write lifecycle is built on
  `open`, `flush` (each `close`), `fsync` and `release` (`core/write/open.rs`,
  `core/write/release.rs`: `fn flush`, `fn fsync`, `fn release_write`). A release that finds
  written, unflushed data discards it (`DISCARDED_AT_RELEASE`).
- **No push invalidation.** `notify.rs` (`trait KernelNotifier`, `fn inval_inode`) drops the
  kernel's cached attributes when a file's ETag changes. The NFS client has no such channel;
  it validates its caches only by the attributes it is sent (size, `mtime`, `ctime`).
- **Inode numbers are per process.** `inodes.rs` (`struct InodeTable`) hands out numbers from
  `FIRST_DYNAMIC_INO` in order of first sight. An NFS handle must outlive the process if the
  kernel mount survives a restart.
- **Implicit folders have no identity.** `EntryMeta::implicit_dir` has `node_id: None` and no
  times; the baseline report notes "Folder times on the mount read as 1970-01-01". The NFS
  client decides whether a directory changed from its attributes, so a folder whose times never
  change would show a stale listing forever.

## Goals

- `N0`: a yes or no, on evidence, to the questions below before `N1` starts.
- `N1`: `agent-fs mount <mountpoint>` on macOS mounts through loopback NFSv3, with no
  privileges beyond what `mount_nfs` needs for a user-owned mount point.
- The same core behaviour as the FUSE mount: conditional saves, `ESTALE`-class conflicts
  never overwrite, the status folder, rejected names, links, the error log.
- No request waits for another, except where the core already orders them (the per-file
  InodeLock and write-state lock).
- File handles survive a restart of the mount process for every entry that has a server node
  id, so a restarted mount can serve the kernel mount left behind.
- Tested in Docker: the existing `docker/mount-e2e/` pytest, `fsx` and `pjdfstest` suites run
  against the NFS backend through the Linux NFS client, with their own failure baseline.
- Gate `G1` "Agent speed", macOS row (roadmap): `git clone`, `npm ci`, `npm install` after a
  bump, `rm -rf node_modules` and `grep -r` over a knowledge folder through the macOS mount take
  no more than 5 times local disk, measured with the `B1` harness on the production-like
  profile. The Linux FUSE baseline these must be compared with: `npm ci` 110.1 s, 22x local
  (`docs/benchmarks/2026-11-09-baseline-report.md`, section 6); `MT1`–`MT5` own bringing it
  to 5x, and the NFS backend must not lose what they win.

## Non-goals

- NFSv4, Kerberos, `rpcbind` registration, or serving any host but `127.0.0.1`.
- macFUSE, FUSE-T or any kernel extension.
- Cross-mount locks. `flock` and `fcntl` locks stay local to one mount, as with FUSE today.
- Extended attributes. NFSv3 has none; the macOS fallback (AppleDouble `._*` files) is
  refused, see "macOS specifics".
- Push invalidation from the server. Freshness stays bounded by short attribute times.
- Unicode normalization of names. A name is the bytes the program gave (macOS programs may
  send NFD); the server stores it as given, as for every other client.
- Windows (a later WinFsp item in the roadmap).

## Design

### N0: the spike

A throwaway branch, not merged. It wires the vendored `nfsserve` to `MountCore` with only
what the questions need (no silly rename, no `JUKEBOX`, minimal error mapping), and logs every
RPC with its procedure, handle and stability level. Its results are written into this spec as
an "Evidence" section by the `N0` PR (the only file that PR changes), the way the FUSE spike's
numbers open the mount spec.

**What it must prove.**

| # | Question | How | Go when |
|---|---|---|---|
| Q1 | The client says when a file is complete. | Reply `UNSTABLE` to every `WRITE` with a write verifier; implement `COMMIT` as a save (`MountCore::fsync`). Run `cat a > b`, `python -c 'open(p,"w").write(s)'`, an editor-style save (temp file, `fsync`, rename), `cp -r` of 1,000 small files, `printf x >> f`. | Every file is on the server, byte for byte, when `close()` returns, on Linux and on macOS: a `COMMIT` or a `FILE_SYNC` `WRITE` arrives before `close()` returns. |
| Q2 | Files nobody writes to are saved by the idle timer. | `touch new`, `: > f`, `exec 3>f; exec 3>&-`. | The created or truncated file is on the server within the idle time (2 s) plus 1 s. |
| Q3 | Save errors reach the program. | Make the server reject a save (another writer saves first). | `close()` or `fsync()` returns an error (`EIO`) on Linux and macOS, and the next open shows the other writer's version. |
| Q4 | Handles survive a restart. | Handle = server node id (files) or path (folders), with a persistent key (see "File handles"). `kill -9` the mount process, start it again on the same port. | A process holding a file open keeps reading it; a shell whose working folder is in the mount runs `ls` without `ESTALE` for a path that fits the handle; uncommitted writes are re-sent by the client after the verifier changes and land on the server; no "fileid changed" message in the Linux kernel log. |
| Q5 | macOS caches as configured. | Two mounts (Linux FUSE and macOS NFS) on one server; change content, add and delete names on one, watch the other. Count RPCs for `ls -l` over 20,000 entries and `grep -r` over 5,120 files. | Changes show within 2 s with `actimeo=1`; a reader never sees bytes of two versions within one read session; `rdirplus` is honoured (no per-entry `LOOKUP` storm on `ls -l`); `open()` revalidates attributes (close-to-open). |
| Q6 | macOS volume behaviour. | Non-root `mount_nfs` on a user-owned folder with `nobrowse`; `mdutil -s`; `cp` of a file carrying `com.apple.quarantine`; a Finder copy into the mount; `umount` as the user; a forced unmount with a busy process. | The mount works without `sudo`; Spotlight does not index (no `mds` requests in the request counts); `cp` and Finder copies succeed or print a warning only, with `._*` refused; unmount works as the user. |
| Q7 | Throughput is in the FUSE range. | The baseline report's `npm ci --no-bin-links` from a warm cache, Linux NFS client in Docker, same machine as a FUSE run. | Within 1.5x of the FUSE run's time and request count. |

**How.** First in a privileged Linux container (the e2e stack's mount image plus `nfs-common`),
mounting with `mount -t nfs`. Then once on a real Mac: a macOS VM (Tart or UTM) or a GitHub
`macos-15` runner, never the developer's macOS host (CLAUDE.md). The Mac run needs a server:
run it natively on the VM or runner with Homebrew Postgres and MinIO, or point it at a Linux
host's server over the network.

**Go or no-go.** Go when Q1–Q4 and Q6 pass on macOS and Q5 and Q7 pass on Linux, with Q5's
macOS numbers recorded. Q4's folder case may fail for long paths only; that is expected
("File handles"). A Q6 failure for Finder copies alone is a go with the open question below.
A failure of Q1, Q3 or Q4's file cases on macOS is a no-go.

**Fallback on no-go (owner's decision).** macOS gets a read-mostly local sync instead of a
mount: `agent-fs sync` keeps a local folder in step with a subtree (pull on start and on a
timer, push local edits as conditional writes, conflicts to the error log). That needs its own
spec and replaces `N1` in the roadmap; nothing below applies then.

### N1: architecture

```
crates/
├── agent-fs-nfsserve/        # NEW: vendored nfsserve (BSD-3-Clause), modified
│   ├── LICENSE-nfsserve      # the upstream licence text, unchanged
│   └── src/                  # XDR, RPC, MOUNT, NFSv3 handlers; trait NfsBackend
├── agent-fs-mount/
│   └── src/
│       ├── core/             # unchanged API, plus the few additions below
│       ├── adapter.rs        # FUSE (Linux only), unchanged
│       ├── runner.rs         # FUSE runner; its shutdown sequence moves to session.rs
│       ├── session.rs        # NEW: the backend-neutral shutdown (trait Session, fn shut_down)
│       └── nfs/              # NEW: cfg(unix), built on Linux and macOS
│           ├── mod.rs        # struct NfsMount: impl NfsBackend over MountCore
│           ├── handles.rs    # handle format, MAC, the handle <-> inode table
│           ├── open_files.rs # synthetic open handles, the idle timer
│           ├── replies.rs    # Errno -> nfsstat3, fattr3 from Attr
│           ├── replay.rs     # JUKEBOX and joining a retried call
│           ├── command.rs    # mount_nfs / mount -t nfs / umount per OS
│           └── runner.rs     # bind, mount, reattach, shutdown
└── agent-fs-cli/             # `mount` feature builds on Linux and macOS
```

- **A second adapter over the same core.** `nfs::NfsMount` holds a `MountCore` (cheap to
  clone, `core/mod.rs`) and translates each NFS procedure into the core calls the FUSE adapter
  already makes. All behaviour stays in `core`; the NFS adapter owns only what NFS adds: handles,
  synthetic opens, the procedure mapping and the mount commands.
- **No global lock.** The vendored server already spawns one tokio task per RPC
  (`rpcwire.rs`, `SocketMessageHandler::read`). Each task calls the core directly. At most
  `nfs_max_rpcs` (default 128) RPCs run at once; the socket read loop waits for a slot, so
  memory for `WRITE` payloads stays bounded. `Remote` keeps bounding server requests at 64
  (`max_in_flight`).
- **cfg layout.** `nfs` is `cfg(unix)` with no cargo feature: it is plain tokio TCP and
  `std::process`, so it builds and its tests run on macOS and Linux. `adapter`, `runner` and
  `fuser` stay Linux-only. The CLI's `mount` feature drops its `target_os = "linux"` gate;
  `--backend fuse` is compiled only on Linux.
- **Vendoring.** `agent-fs-nfsserve` is copied from upstream `xetdata/nfsserve` at a pinned
  commit (named in the crate's `README`), not from Turso's fork, so one licence notice covers
  it; any code taken from Turso's copy also carries its MIT notice. The crate keeps
  `LICENSE-nfsserve` (BSD-3-Clause, compatible with the core's Apache-2.0), and each file keeps
  the upstream copyright line with "modified for agent-fs". `P1` adds the notice to the release
  artifacts' third-party licences. The crate is a workspace member, so it is brought to pass
  `cargo clippy --all-targets -- -D warnings`; it is changed heavily anyway:
  - `trait NFSFileSystem` (file-id based) becomes `trait NfsBackend`, taking and returning
    opaque handles (`nfs_fh3`) instead of `fileid3`;
  - `WRITE` returns the backend's stability and verifier; `COMMIT` is implemented;
  - `CREATE` passes the mode and the `EXCLUSIVE` verifier to the backend;
  - `RMDIR` gets its own handler; `SETATTR` checks `sattrguard3` (`NFS3ERR_NOT_SYNC`);
  - a backend may answer `NFS3ERR_JUKEBOX` ("Long calls");
  - `MNT` asks the backend whether to hand out the root handle ("Access").

### Core additions

The adapter needs a few things the FUSE path did not:

| Addition | Where | Why |
|---|---|---|
| `Attr.change: u64` | `attr.rs`, set in `Attr::from_meta`, `local_attr`, `show_unsaved_write` | NFS clients detect change from `mtime`, `ctime` and size only. Two saves in the same millisecond with the same size would look unchanged. Files: the server `version`; a file being written: a local counter bumped on each write; folders: the listing generation below. |
| Folder listing generation | `core/dir.rs`, kept per folder inode | A folder's generation is bumped when this mount changes a name in it, and when a listing (or a subtree snapshot, `core/prefetcher.rs`) returns names or kinds whose digest differs from the last one. If `MT1`'s "stored folder times" already guarantee a folder time that changes whenever its names change, `N1` uses them instead. |
| `MountCore::revalidate_folder(ino)` | `core/dir.rs` | Lists the folder when its last listing is older than `metadata_freshness` (1 s), sharing the listing with the next `READDIR` (see "Attribute caching"). |
| `MountCore::ino_for_path(&FsPath)` | `core/lookup.rs` | After a restart a handle names a path (or a node id resolved to one); this walks `lookup` from the root to get its inode. |
| `MountCore::resolve_node(NodeId)` | `core/lookup.rs`, using `POST /v1/lookup` (`LookupRequest { node_ids }`, `crates/agent-fs-proto/src/api.rs`) | Turns a node-id handle from before a restart into a path. The server keeps a node's id across overwrites (`store/write.rs`, `fn upsert_node`) and moves (`store/moves.rs`), so the id follows the file. |
| A no-op `KernelNotifier` | `notify.rs`, the existing `NoopNotifier` | There is nothing to invalidate; the NFS client learns from attributes. |

No server change is needed.

### File handles

NFSv3 handles are at most 64 bytes (`NFS3_FHSIZE`). The format:

```
byte 0       format version (1)
byte 1       kind: 0 root, 1 node, 2 path, 3 hashed path, 4 local, 5 virtual
bytes 2..    payload (by kind, below)
last 8       MAC: HMAC-SHA-256(handle key, bytes 0..end of payload), truncated
```

| Kind | Payload | Used for | After a restart |
|---|---|---|---|
| root | none | the mount root | resolves |
| node | 16-byte server node id | files, links, anchors (every entry with `node_id`) | resolved with `resolve_node`; outside the mount root, gone or concealed: `NFS3ERR_STALE` |
| path | 2-byte incarnation, then the path relative to the mount root, up to 52 bytes | folders without a node id (implicit and local) | the path is looked up (`ino_for_path`); incarnation other than 0, or not a folder: `NFS3ERR_STALE` |
| hashed path | 2-byte incarnation, 16-byte SHA-256 prefix of the relative path | the same, for longer paths | `NFS3ERR_STALE` (the hash cannot be reversed) |
| local | 8-byte process id (random per start), 8-byte inode | files created in this mount and not saved yet | `NFS3ERR_STALE` (unsaved data did not survive anyway) |
| virtual | 1 byte (`VirtualNode`) | `/.agent-fs/`, its files, `/.metadata_never_index` | resolves |

Rules and reasons:

- **One handle per inode, for the process lifetime.** `handles.rs` keeps a two-way table,
  handle to `Ino` and `Ino` to handle, filled the first time a handle is handed out
  (`LOOKUP`, `CREATE`, `MKDIR`, `READDIRPLUS`). A file created locally keeps its local handle
  after its first save gives it a node id: a second handle for the same file would be a second
  file to the client, with its own page cache. Like the core's inode table, the table is never
  pruned (mount spec, "Known limitations").
- **Folders are keyed by path because the server keys them by path.** An implicit folder has no
  row to carry an identity. A folder renamed in this process keeps its handle (the table follows
  the inode, `InodeTable` moves the path); after a restart that handle names the old path, which
  is either gone (`NFS3ERR_STALE`) or now holds another folder. The incarnation keeps two live
  folders from sharing bytes: when a path's natural handle is already bound to another inode
  (the old folder was renamed away and a new one made at its path), the next incarnation is
  used.
- **Path handles are inline when they fit** so that most folder handles survive a restart with
  no state on disk. A persistent journal of hashed paths was considered and left out (see "Open
  questions"); `N0` Q4 measures how the clients recover from a stale folder handle.
- **`fileid` comes from the handle, not the inode**, because the Linux client rejects an object
  whose `fileid` changes ("fileid changed", then `EIO`), and inode numbers change across
  restarts. Node: the node id's two 64-bit halves XORed; path kinds: the first 8 bytes of the
  path hash; local: the inode with the top bit set; root 1; values below 16 are moved above it.
- **The MAC makes handles unforgeable** by other local users (see "Access"). The handle key
  is 32 random bytes in the mount's state file.

**The state file.** `<cache-dir>/nfs-<first 16 hex of SHA-256(mount point)>.state`, mode
0600, JSON: format version, handle key, port, server label, mount root. It sits beside the
`mount-<random>/` work folders (`workdir.rs`), which the crash cleanup removes; the state file
is never removed by that cleanup. It is created by a fresh mount, reused by a reattach (below)
and removed after a clean unmount, when no kernel mount holds its handles any more.

### Procedure mapping

`ino` below is the handle's inode from `handles.rs`. "Handle op" and "name op" decide how
`ENOENT` maps ("Errors").

| NFSv3 procedure | Core call | Notes |
|---|---|---|
| `NULL` | none | |
| `GETATTR` | `getattr(ino)`; for a folder, `revalidate_folder(ino)` first | The orphan rule (`orphan_attr`) answers only while a synthetic handle is open on it; otherwise an orphan is `NFS3ERR_STALE`. |
| `SETATTR` | size: `setattr(ino, Some(fh), SetAttr { size })` on the synthetic write handle (opened with `truncate` when size is 0); mode, owner, times: accepted, not stored | As in FUSE (mount spec, "Permissions and modes"). `sattrguard3` compares `ctime` with the current attributes. |
| `LOOKUP` | `lookup(parent, name)` | `Lookup::NotFound` is `NFS3ERR_NOENT`. macOS metadata names answer `NOENT` with no request ("macOS specifics"). |
| `ACCESS` | `getattr(ino)` | Granted from the shown mode and `--read-only`; the server stays the authority (a `403` on the real call is `NFS3ERR_ACCES`). |
| `READLINK` | `readlink(ino)` | |
| `READ` | `read(fh, offset, count)` on the synthetic read handle (opened by the first `READ`) | `eof` when `offset + returned >= size`. The post-op attributes are the pinned version's, so the client sees the size that matches the bytes. |
| `WRITE` | `write(fh, offset, data)` on the synthetic write handle (opened by the first `WRITE`) | Stability: see "Synthetic open handles". |
| `CREATE` | `UNCHECKED`: an existing file is opened (size 0 in `sattr3` truncates), else `create(parent, name, mode)`; `GUARDED`: `create` after the core's name check, `NFS3ERR_EXIST` if the mount sees an entry; `EXCLUSIVE`: `create(..., exclusive)` with the verifier | The `create` result's `Opened` becomes the synthetic write handle. Reply times equal what a later `GETATTR` shows (CLAUDE.md, the pjdfstest `O_CREAT\|O_EXCL` gotcha). |
| `MKDIR` | `mkdir(parent, name)` | A local empty folder, as in FUSE. |
| `SYMLINK` | `NFS3ERR_PERM` until `MT4`; then the core's symlink call | Links are admin-managed today (mount spec, "Links"). |
| `MKNOD` | `NFS3ERR_PERM` | No special files. |
| `REMOVE` | `unlink(parent, name)`; a silly-renamed name: no request | See "Silly rename". |
| `RMDIR` | `rmdir(parent, name)` | |
| `RENAME` | `rename(parent, name, newparent, newname, false)`; a silly rename: `unlink` of the source | |
| `LINK` | `NFS3ERR_PERM` | No hard links. |
| `READDIR`, `READDIRPLUS` | cookie 0: `opendir(ino)`, the listing kept under a new cookie verifier; later cookies: pages of that listing (`readdir_each`) | `READDIRPLUS` returns each entry's handle and attributes (from the listing, `MT1` primes them). An unknown verifier with a cookie other than 0 is `NFS3ERR_BAD_COOKIE` and the client starts over. A listing is dropped after the last page or 30 s idle (`releasedir`). The status folder and `.metadata_never_index` are left out of the root's listing, as in FUSE. |
| `FSSTAT` | `statfs()` | Synthetic capacity, as in FUSE. |
| `FSINFO` | constants | `rtmax`/`wtmax` 1 MiB, `rtpref`/`wtpref` 1 MiB, `dtpref` 64 KiB, `maxfilesize` = `MAX_FILE_BYTES` (5 GiB), `time_delta` 1 ms (the server's precision), `FSF_HOMOGENEOUS \| FSF_CANSETTIME`, plus `FSF_SYMLINK` once `MT4` lands. |
| `PATHCONF` | constants | `name_max` 255 (`MAX_NAME_BYTES`), `no_trunc`, `chown_restricted`, case sensitive and case preserving (server paths are). |
| `COMMIT` | `fsync(fh)` on the synthetic write handle; none open: success | Replies with the write verifier. |
| `MOUNT` `MNT` | the root handle, only inside the mount window ("Access") | `MNT3ERR_ACCES` otherwise. |
| `MOUNT` `UMNT`, `UMNTALL`, `DUMP`, `EXPORT`, `NULL` | none | `EXPORT` lists `/` only. |

### Synthetic open handles

NFS has no open or close, so `open_files.rs` opens core handles itself and decides when they
end. Per inode it keeps at most one read handle and one write handle (`Fh` from the core),
behind an async mutex so that two concurrent first `WRITE`s open once.

- **The first `WRITE` opens.** It calls `MountCore::open(ino, mode)` with `write` and `read`
  set (later `READ`s through the same handle see the buffer, mount spec "Within one mount, a
  reader sees unsaved writes"). When the first write starts exactly at the file's current size
  and the size is not 0, the mode also has `append`, so `>>` buffers only the new bytes and is
  saved with the server's append (`BufferMode::Append` in `buffer.rs`); any other offset later
  switches the buffer to whole-file (`MountCore::write` calls `switch_to_whole`). NFS clients
  send `WRITE`s in parallel and out of order; a write past the end therefore switches to
  whole-file and loads the content, which is correct and costs one load.
- **`SETATTR` size opens** the write handle with `truncate` when the new size is 0, so
  `echo two > f` (`SETATTR` size 0, then `WRITE`, then `COMMIT`) uploads once, not twice as
  the FUSE path's `cat a > b` does today (mount spec, "Request counts").
- **`CREATE` opens**: its `Opened` is the write handle, so `touch new` needs no extra open.
- **`COMMIT` saves.** It calls `fsync`, which always uploads a dirty file
  (`fn save_handle` with `may_wait_for_release: false`). Its error is the `COMMIT`'s error,
  which the client returns from `close()` or `fsync()`.
- **`WRITE` stability.** An `UNSTABLE` request is written to the buffer and answered
  `UNSTABLE`. A `DATA_SYNC` or `FILE_SYNC` request is written and then saved (`fsync`) before
  the answer, because RFC 1813 lets the server commit more than asked, never less. The Linux
  client sends a single `FILE_SYNC` `WRITE` instead of `WRITE` plus `COMMIT` when a file's dirty
  data fits in one request, so each small file costs one save, and `MT3` groups concurrent
  saves into batches.
- **The write verifier** is 8 random bytes per process. A restarted mount answers with a new
  one, so the client re-sends every write it had not seen committed (RFC 1813, section 3.3.7).
  A truncate the old process answered but never saved is not re-sent; it is lost, and the
  client's data that follows still lands on top of the loaded content.
- **The idle timer.** A synthetic handle with no `READ`, `WRITE`, `SETATTR` or `COMMIT` for
  `nfs_idle_save` (default 2 s) ends: a dirty write handle is saved (`fsync`) and then
  released (`release`); a read handle is released. This is what saves `touch new`, `: > f`
  and a file whose client never sent a `COMMIT`, and it frees buffers. Calling `fsync` first is
  required: the core's `release` discards written data that no flush saved.
- **A failed idle save is remembered.** The client may still send a `COMMIT` for data it
  believes is stored. The handle's inode is marked "save failed"; the next `COMMIT` or `WRITE`
  for it answers `NFS3ERR_IO` once, so the error still reaches `close()`. The failure is in
  `/.agent-fs/errors` either way (`log_failure_records`).
- **Writes after close are saved.** A memory mapping written back after the last `close()`
  arrives as `WRITE` and `COMMIT` like any other, so it is saved; the FUSE path discards it
  (`WRITE_AFTER_RELEASE`). The difference is documented.

### Exclusive create

`CREATE` `EXCLUSIVE` carries an 8-byte verifier so that a retransmitted request can be told
apart from a second creator (RFC 1813, section 3.3.8). The core makes the exclusive create
(`create` with `mode.exclusive`, as `MT2` defines it: exclusivity checked by the server). The
adapter keeps `(parent handle, name) -> (verifier, handle)` for the last 4,096 exclusive creates
or 10 minutes. A request whose key and verifier match returns the same handle and attributes
with no request; the same key with another verifier is `NFS3ERR_EXIST`. The client then sends
`SETATTR` with the real mode and times, which are accepted and not stored. Across a restart the
table is lost and a retransmission answers `NFS3ERR_EXIST`; the window is one RPC timeout.

### Silly rename

Both clients rename a file that is unlinked while a process still has it open to a hidden
name and remove it at the last close: Linux `.nfs` followed by hex digits, macOS `.nfs.`
followed by hex digits and dots. Passed through, that would be a server move and then a
delete, and the file would be visible to other mounts under the hidden name in between.

The adapter treats a `RENAME` whose target is in the source's folder and matches
`^\.nfs[.0-9a-fA-F]+$` as an `unlink` of the source. The inode becomes an orphan
(`Binding::Orphaned`, mount spec "Buffers belong to the inode"): reads and writes through its
handle keep working and are never uploaded. The adapter remembers the hidden name in that
folder, answers `LOOKUP` of it with the orphan and its later `REMOVE` with success, sending
nothing. Creating such a name otherwise is refused (`NFS3ERR_PERM`).

### Long calls (`NFS3ERR_JUKEBOX`)

The mount options use a soft mount with a short timeout so that a dead mount process fails
programs in seconds instead of hanging them. But a save of a large file, a load into a write
buffer, or a hung server (the core's metadata timeout is 10 s, three attempts, mount spec
"Configuration") can take longer than the client waits.

- Every procedure whose core call has not finished after `nfs_reply_deadline` (default 3 s)
  answers `NFS3ERR_JUKEBOX` and the call keeps running. The client waits and sends the request
  again.
- `replay.rs` keys a running or just-finished call by procedure and arguments (handles, names,
  offset, count, verifier). A request that matches a key that was answered `JUKEBOX` joins the
  call and gets its result; the key is consumed. A key not answered `JUKEBOX` is never
  replayed, so a new, identical request (`rm f; touch f; rm f`) runs again.
- The vendored transaction tracker still drops a retransmission (same XID) of a call in
  progress.
- Finished results are kept for 60 s waiting for their retry, then dropped.

`N0` measures the clients' retry delay after `JUKEBOX` (Linux waits 5 s); it is the extra
latency of a save that takes longer than 3 s.

### Errors

The core returns `Errno` (`errno.rs`). `replies.rs` maps it:

| `Errno` | `nfsstat3` | Notes |
|---|---|---|
| `ENOENT` | `NFS3ERR_NOENT` for name ops (`LOOKUP`, `REMOVE`, `RMDIR`, `RENAME` source); `NFS3ERR_STALE` for handle ops (`GETATTR`, `SETATTR`, `READ`, `WRITE`, `COMMIT`, `ACCESS`, `READLINK`, `READDIR*` of the folder itself) | A handle whose object is gone is stale, by definition. |
| `EACCES` | `NFS3ERR_ACCES` | |
| `EPERM` | `NFS3ERR_PERM` | |
| `EEXIST` | `NFS3ERR_EXIST` | |
| `ENOTDIR`, `EISDIR`, `ENOTEMPTY` | `NFS3ERR_NOTDIR`, `NFS3ERR_ISDIR`, `NFS3ERR_NOTEMPTY` | |
| `EINVAL`, `ENAMETOOLONG` | `NFS3ERR_INVAL`, `NFS3ERR_NAMETOOLONG` | |
| `EFBIG`, `ENOSPC`, `EROFS`, `EXDEV` | `NFS3ERR_FBIG`, `NFS3ERR_NOSPC`, `NFS3ERR_ROFS`, `NFS3ERR_XDEV` | |
| `ESTALE` (a rejected save, move or delete: `412`) | `NFS3ERR_IO` | See below. |
| `ETIMEDOUT`, `EIO`, `ELOOP`, anything else | `NFS3ERR_IO` | NFSv3 has no timeout status. |
| (adapter) malformed handle, bad MAC, unknown format version | `NFS3ERR_BADHANDLE` | |
| (adapter) well-formed handle that does not resolve | `NFS3ERR_STALE` | |

**`ESTALE` is not `NFS3ERR_STALE`.** In FUSE, `ESTALE` is a reply to one call: "the file
changed since this mount saw it" (mount spec, "Lost saves"). In NFS, `NFS3ERR_STALE` is a
statement about the handle: the client marks the inode stale and fails every later call on it
until a new `LOOKUP`, and a stale folder handle in `RENAME` or `REMOVE` would poison the folder.
A lost save is about one version, not the object, so it is `NFS3ERR_IO`: the program gets `EIO`
from `write`, `close` or `fsync`, and `/.agent-fs/errors` has the line with both versions
(unchanged core behaviour). The precise `ESTALE` is a FUSE-only nicety; the README says so.

### Attribute caching and freshness

The FUSE mount gives the kernel 1 s for attributes and entries and re-lists on every `opendir`
(mount spec, "Freshness across mounts"). The NFS client has its own rules, so the adapter
gives it what it needs to reach the same freshness:

- **Mount options `actimeo=1`.** Attributes are trusted for 1 s, matching the core's
  `metadata_freshness`. Most `GETATTR`s then hit a fresh core record and send no request.
- **Content.** The client keeps a file's pages while its size, `mtime` and `ctime` are
  unchanged, and checks them at each `open()` (close-to-open). `ctime` is `mtime` plus
  `Attr.change mod 1,000,000` nanoseconds: every new version changes it, even inside one
  millisecond, without moving it outside that millisecond. This replaces `notify_inval_inode`.
- **Names.** The client keeps a folder's listing and its positive and negative name entries
  while the folder's attributes are unchanged. A folder reports `mtime` = the time of its last
  generation bump and `ctime` = that plus the generation. A folder's `GETATTR` after its 1 s
  calls `revalidate_folder`, which lists it; the `READDIR` that usually follows uses that
  listing (or the subtree snapshot of a recursive read), so `ls` costs one listing, as in FUSE.
  Folders whose last listing had more than one page (over 1,000 entries) are revalidated at
  most every `nfs_large_folder_revalidate` (default 10 s): `ls -l` over 20,000 entries lists 20
  pages, and revalidating them every second would multiply that.
- **Freshness across mounts on NFS:** content and attributes within 1 s; new and deleted names
  within 1 s, within 10 s in folders over 1,000 entries. The README states both.
- **Virtual files** (`/.agent-fs/status`, `/.agent-fs/errors`) report the time of each
  `GETATTR` as `mtime` and their current length as size, so the client reads them fresh after
  each 1 s.

### Locks

`locallocks` on macOS and `nolock` on Linux: `flock` and `fcntl` locks are kept by the client
kernel and never reach the server, which has no NLM service. They work within one mount and not
across mounts, which is what the FUSE mount gives today. The README states it.

### macOS specifics

- **Mount command** (`nfs/command.rs`):

  ```
  /sbin/mount_nfs -o vers=3,tcp,port=P,mountport=P,locallocks,soft,intr,timeo=50,retrans=2,
                     actimeo=1,rdirplus,rsize=1048576,wsize=1048576,nobrowse[,rdonly]
                  127.0.0.1:/ <mountpoint>
  ```

  `timeo=50,retrans=2`: a dead mount process fails a call after about 15 s; a live one always
  answers within `nfs_reply_deadline` (3 s), so the timeout fires only when the process is gone.
  `rdirplus` is off by default on macOS and is what makes `ls -l` one listing.
  `rsize`/`wsize`: `N0` records what macOS accepts and the plan uses the largest. `nobrowse`
  keeps the volume out of Finder's sidebar and from Spotlight's volume list.
- **Linux command** (the test vehicle): `mount -t nfs -o vers=3,proto=tcp,port=P,mountport=P,
  mountproto=tcp,nolock,soft,timeo=50,retrans=2,actimeo=1[,ro] 127.0.0.1:/ <mountpoint>`.
  Linux uses `READDIRPLUS` by default. It needs root and `mount.nfs` (`nfs-common`).
- **Spotlight.** The root serves a virtual, empty, read-only `/.metadata_never_index`
  (`VirtualNode`, kind 5 handles), which Spotlight checks on a volume root, in addition to
  `nobrowse`. Neither is listed in the root's listing. `N0` Q6 confirms with `mdutil -s` and
  the request counts.
- **macOS metadata names.** A new setting `macos_metadata_names`, default on macOS:
  `._*`, `.DS_Store`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`,
  `.VolumeIcon.icns`, `.apdisk`. Creating or renaming onto such a name is `NFS3ERR_PERM` (the
  core's rejected-name check, `check_create_name`), and a `LOOKUP` of one answers
  `NFS3ERR_NOENT` with no request. Finder and the system look these names up in every folder
  they open; each would otherwise be a server `stat`. It is a separate list from
  `rejected_names` so that a `--config` that replaces `rejected_names` (as the benchmark's
  `mount.toml` does) keeps it; an empty list turns it off. A server entry with such a name
  (uploaded through the API) is invisible on macOS; the README says so.
- **AppleDouble.** NFSv3 has no extended attributes, so macOS stores them in `._name` files.
  Refusing those means extended attributes cannot be set: `cp` of a file with
  `com.apple.quarantine` copies the content and warns. `N0` Q6 checks Finder copies.
- **Ownership.** Entries show `--uid`/`--gid`, which default to the mount process's user
  (`process_owner`), as in FUSE.
- **Cache folder.** `--cache-dir` defaults to `~/Library/Caches/agent-fs` on macOS
  (`/var/cache/agent-fs` stays the Linux default).

### Access

The NFS port is a TCP port on `127.0.0.1`: any local user can connect, and `AUTH_UNIX`
credentials are whatever the caller claims. The FUSE mount relies on the kernel and
`allow_other`; here the adapter guards itself:

- **Handles carry a MAC** keyed by the state file (mode 0600), so another user cannot forge
  one, the root's included.
- **`MNT` answers only in the mount window**: from just before the runner starts `mount_nfs`
  until it returns. Every other `MNT` is `MNT3ERR_ACCES`. A reattach needs no `MNT`: the kernel
  already holds the root handle.
- **Credentials.** A call whose `AUTH_UNIX` uid is neither the mount process's uid nor 0 is
  `NFS3ERR_ACCES`. A forged uid passes this check, so it stops mistakes, not attacks; the MAC
  stops attacks.

The mount acts with the token's rights for whoever passes these checks, as the FUSE mount does
for every user of its container (mount spec, "Ownership and access across containers").

### Mount lifecycle

`nfs/runner.rs`, following `runner.rs`:

1. **Start.** Read the state file for this mount point and the system's mount table (Linux
   `/proc/self/mountinfo`; macOS `getfsstat(2)`, plus `nfsstat -m` for the port).
   - An NFS mount from `127.0.0.1` is there, the state file names its port, and its server
     label and root match this run: **reattach**. Bind that port; if the bind fails, fall
     through to the next case.
   - A stale mount without a usable state file: force unmount (`/sbin/umount -f` on macOS,
     `umount -f -l` on Linux), log it, remove the state file.
   - Then a fresh mount: bind `127.0.0.1:0` (or `--nfs-port`), write a new state file with a
     new handle key, open the mount window, run the mount command, close the window.
2. **Serve** until a signal, or until the mount disappears from the mount table (polled every
   second; this is the external unmount, `Ending::Unmounted` in `runner.rs`).
3. **Shut down** with the FUSE mount's budget (flush deadline 20 s, plus 5 s; mount spec,
   "Command"), through the shared `session.rs`:
   1. `umount` (not forced) while still serving: the client writes back its dirty pages
      (`WRITE`, `COMMIT`) and unmounts if no process uses the mount.
   2. Busy: Linux `syncfs` on the mount point then `umount -l` (open files keep being served
      for the 5 s wait, as with FUSE's lazy detach); macOS `sync` then `umount -f` (macOS has
      no lazy unmount; `N0` Q6 checks that `sync` writes back NFS dirty pages first).
   3. `MountCore::shutdown(deadline)` saves every dirty buffer, including synthetic handles'
      (`core/shutdown.rs`), and logs any it could not.
   4. Remove the state file after a clean unmount, then exit. A second signal forces exit, as
      today (`shut_down_unless_forced`).
4. **Crash.** The kernel mount stays. Programs get errors after about 15 s (soft mount);
   macOS may show its "server connections interrupted" dialog. The next `agent-fs mount` on the
   same mount point reattaches; the README also gives `umount -f <mountpoint>` for manual cleanup.

### Status folder

`/.agent-fs/` is served unchanged through virtual handles. The `status` file gains
`backend: nfs`, `port`, RPCs in flight, `JUKEBOX` answers, and open synthetic handles.

### CLI

```
agent-fs mount <mountpoint> [--backend fuse|nfs] [--nfs-port N] ...the existing flags
```

- `--backend`: default `fuse` on Linux, `nfs` on macOS. `fuse` on macOS is refused with
  "FUSE is Linux-only; use --backend nfs". `nfs` on Linux is the test vehicle and needs root.
- `--nfs-port` (default 0: the system picks a free port, which avoids the probe race in
  Turso's search from 11111).
- New settings in `--config` (`MountSettings`): `nfs_idle_save` (2 s), `nfs_reply_deadline`
  (3 s), `nfs_large_folder_revalidate` (10 s), `nfs_max_rpcs` (128), `macos_metadata_names`
  (the list above). Each is refused at 0 with the existing `ConfigError::Zero`, except the
  list.
- On macOS the mount needs no `sudo` when the user owns the mount point (`N0` Q6 confirms).

## Testing

| Where | What it proves |
|---|---|
| `crates/agent-fs-nfsserve` unit tests | XDR round trips of every procedure's arguments and results; `COMMIT`, `RMDIR` and `JUKEBOX` encoding; `sattrguard3`; the `MNT` window refusal. |
| `crates/agent-fs-mount/tests/it/nfs/` (new modules in the existing `tests/it` binary, against a real server via testkit; kernel-free, runs on macOS dev machines too) | Handle encode/decode, every kind, the 64-byte limit at a 52-byte path, a bad MAC is `BADHANDLE`; one handle per inode across `LOOKUP`, `CREATE` and `READDIRPLUS`; a local handle stays after the first save; incarnation on path reuse; after a "restart" (a new `NfsMount` with the same state file) node and inline-path handles resolve and hashed and local ones are `STALE`; a node moved outside the root is `STALE`; `fileid` stable across the restart. |
| same | Synthetic opens on a paused clock: `UNSTABLE` writes then `COMMIT` upload once; `FILE_SYNC` saves before answering; `SETATTR` 0 + `WRITE` + `COMMIT` is one `PUT`; `touch` saved by the idle timer; a write at the end opens append mode (request body = new bytes); a failed idle save answers the next `COMMIT` with `IO` once; the verifier changes across a restart. |
| same | `EXCLUSIVE` with the same verifier returns the same handle and no request; another verifier is `EXIST`. Silly rename: no move request, the orphan stays readable, the hidden name's `REMOVE` sends nothing. `JUKEBOX`: a held save (`hold_requests`, `remote::Hold`) answers `JUKEBOX` at the deadline, the retry joins it, a later identical request runs anew. Error mapping: one case per table row, including `ENOENT` as `NOENT` versus `STALE`. `READDIR` cookies, an unknown verifier is `BAD_COOKIE`. A remote name change bumps the folder generation and its `ctime`; a remote save changes a file's `ctime` within one millisecond. macOS metadata names: `LOOKUP` sends no request, `CREATE` is `PERM`. |
| `nfs/command.rs` unit tests | The option strings per OS and `--read-only`; parsing sample `/proc/self/mountinfo` and `nfsstat -m` text to find a stale mount and its port. |
| `session.rs` unit tests | The existing `runner.rs` shutdown tests, moved, plus the NFS order (unmount, then forced, then save). |
| `docker/mount-e2e/` with `MOUNT_BACKEND=nfs` | The existing pytest suite, `fsx` (including `mmap` operations) and the `pjdfstest` subset, through the Linux NFS client in privileged containers. See below. |
| macOS smoke (`docker/mount-e2e/macos-smoke.sh`) | On a GitHub `macos-15` runner (manual dispatch and on changes under `crates/agent-fs-mount/src/nfs/`) or a macOS VM; never a developer's host. The server runs natively there (Homebrew Postgres and MinIO). Mount without `sudo`; write, read, append, editor-style save, `rm -r`, rename a folder; a lost save gives `EIO` at `close`; `cp` of a quarantined file; `mdutil -s` reports indexing off; `kill -9` and restart reattaches and an open file keeps reading; `umount`; no mount left behind. |
| `B1` harness, `BENCH_MOUNT_BACKEND=nfs` | The npm, `git clone`, `rm -rf`, `cp -r` and `grep -r` rows through the Linux NFS client in Docker, for comparison with FUSE on the same machine. |
| `B1` scenarios on the macOS runner or VM | Gate `G1` macOS row: each scenario at most 5x local disk. |

**e2e stack for NFS.** `docker/mount-e2e/docker-compose.nfs.yaml` overrides the mount
services: `privileged: true` (an NFS mount inside a container needs it), `nfs-common` in the
mount image, and `--backend nfs` in each mount command. `run.sh` takes `MOUNT_BACKEND=fuse|nfs`
(default `fuse`); CI runs both on `ubuntu-24.04`, whose kernel has the NFS client. `mount-a`
stays FUSE in the NFS run, so the two-mount tests check freshness across backends. Tests whose
expected outcome differs carry a marker: `fuse_only` (precise `ESTALE`, write after release
discarded, the `cat a > b` request counts) and `nfs_only` (`EIO` for a lost save, a mapping
written after close is saved, silly rename leaves no server entry). The toxiproxy tests expect
`EIO` instead of `ETIMEDOUT` on NFS.

**pjdfstest baseline.** A separate file, `docker/mount-e2e/known-pjdfstest-failures-nfs.txt`,
in the same format, chosen by `test_suites.py` from `MOUNT_BACKEND`. Its header repeats the FUSE
file's reasons and adds NFS-only ones (for example "client attribute cache": a change made
through another path shows after `actimeo`). One shared file would let a fix on one backend hide
a regression on the other. The CLAUDE.md rule applies to both files: a change that fixes or
adds a failure updates its file, each line with a reason, and fixing beats a new line.

## Rollout and compatibility

- `N0` lands as one PR that adds the "Evidence" section to this spec. The spike code is not
  merged.
- `N1` lands as one PR: the vendored crate, the `nfs` module, the core additions, `session.rs`,
  the CLI flag, the NFS e2e override and baseline, the macOS smoke workflow. FUSE behaviour is
  unchanged; its tests are the regression check.
- The same PR updates, as CLAUDE.md requires for mount behaviour: the mount spec (macOS leaves
  "Non-goals" and "Future work"; a "macOS (NFS backend)" section points here), README "Mount"
  (a macOS subsection: install, the command, freshness on NFS, `EIO` for lost saves, locks,
  refused macOS names, extended attributes, manual cleanup), and CLAUDE.md "Commands"
  (`MOUNT_BACKEND=nfs docker/mount-e2e/run.sh`). The CLAUDE.md rule "never mount the file
  system on the macOS host" stays for development; the smoke test runs on a VM or CI runner.
- `P1` builds and signs the macOS binary with the `mount` feature and ships the nfsserve
  notice.
- `R1` renames mechanically: the state file prefix, the `agent-fs-nfsserve` crate.

## Open questions

1. **A journal for long folder paths.** Folder handles whose path exceeds 52 bytes are hashed
   and go stale after a restart. A small append-only journal (hash to path) beside the state
   file would make them resolve too. Recommended: leave it out unless `N0` Q4 shows that macOS
   does not recover from a stale folder handle with a new `LOOKUP` (a shell needs `cd .` at
   most).
2. **AppleDouble files refused or kept in memory.** Refusing `._*` is simplest and keeps junk
   off the server. If `N0` Q6 shows Finder copies fail outright, the alternative is to keep
   `._*` files in the mount's memory only, never uploaded, lost at exit. Recommended: refuse,
   and switch only on `N0` evidence.
3. **Symlinks on macOS for `G1`.** `G1` requires plain `npm ci` (bin links), which needs `MT4`
   through the NFS `SYMLINK` procedure. The roadmap does not make `N1` depend on `MT4`.
   Recommended: whichever of `N1` and `MT4` lands second wires `SYMLINK` to the core; the
   roadmap could add `MT4` to `N1`'s dependencies to make that explicit.
4. **Which Mac measures `G1`.** The harness spec proposes the Linux NFS client plus one manual
   Mac run. This spec measures the gate's macOS row on a GitHub `macos-15` runner or a macOS VM,
   since the macOS client's caching differs from Linux's. Recommended: the runner, for
   repeatability; the owner confirms the CI cost.
