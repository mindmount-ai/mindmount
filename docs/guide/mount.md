# The mount

Back to the [docs index](README.md). A guided first run is in [Two agents, one folder](tutorial-two-agents.md).

`mindmount mount` shows a tenant's files (or one subtree of them) as a folder, so programs
that only know how to read and write files can work on mindmount. It has two backends. On Linux
the default is FUSE; the mount is part of every Linux build of `mindmount` (the `Dockerfile`'s
`mount` target holds that binary) and needs `/dev/fuse` and `fusermount3` (the `fuse3`
package: `fuser` always mounts through `fusermount3`, even as root). On macOS the only
backend is NFS, a small NFS server inside the process that the system's `mount_nfs` mounts;
see [The mount on macOS](macos.md). Never run the FUSE mount on a macOS or Windows host.
`--backend nfs` also runs on Linux (as root, with `mount.nfs` installed), where it is
tested.

```
mindmount mount <mountpoint> [--server URL] [--root /path] [--read-only] [--no-exec]
               [--token-file F | --token JWT] [--tenant T]
               [--uid N --gid N] [--backend fuse|nfs] [--cache-dir D] [--config F] [-q|--quiet]
```

- `<mountpoint>`: where to mount; created if missing. A stale mount left there by a dead
  process is lazily unmounted on start.
- `--server` (`MINDMOUNT_SERVER`, default `http://localhost:7070`): the mindmount server.
- `--root` (default `/`): the server path shown at the mount point. Several subtrees mean
  several mounts.
- `--read-only`: every write returns `EROFS` locally, with no request.
- `--no-exec`: no file shows as executable, so `./run.sh` is refused, for root too. It does not
  stop `bash run.sh` or `python x.py`: those only read the file. Use it on a machine where an
  administrator works as root in a folder that agents can write. See
  [Executable files](#executable-files).
- A `create`, `mkdir` or `rm` in a folder the server shows as not writable returns `EACCES` at once, for
  root too, with no request.
- `--token-file` (`MINDMOUNT_TOKEN_FILE`): a JWT file, re-read when it changes and after a
  `401` (the request is then retried once). It conflicts with `--token`, as for every command.
- `--token` (`MINDMOUNT_TOKEN`): a fixed JWT. With neither, the mount uses open mode (no
  token) in `--tenant` (`MINDMOUNT_TENANT`, default `default`), which works only when the
  server runs with `auth.mode = "none"`.
- `--uid` / `--gid`: the owner shown for every entry; give both or neither. Set them to
  the workload's user. They default to the mount process's own user and group. With FUSE
  the mount is opened to other users (`allow_other`); the kernel checks the shown modes
  and the server checks the token. An NFS mount is open to every user and
  program of the machine, with the mount's token (see [The mount on macOS](macos.md#install-and-mount)).
- `--backend` (`fuse` on Linux, `nfs` on macOS): how the mount reaches the kernel. `nfs` saves
  a file after a pause in its writes instead of at `close`, and keeps macOS's own files
  local (see [The mount on macOS](macos.md)). The other flags mean the same on both.
- `--cache-dir` (default `/var/cache/mindmount`, `~/Library/Caches/mindmount` on macOS): a parent folder for the mount's content
  cache and write buffers. Several mounts may share it: each works only inside its own
  locked `mount-<random>/` folder and removes only the marked folders that crashed mounts
  left behind, never anything else.
- `--config`: a TOML file with tuning settings (see [Mount settings](#mount-settings)).
- `-q` / `--quiet` (`MINDMOUNT_QUIET`, which takes true/false, 1/0, yes/no or on/off): hide the
  mount's start, stop and save-report lines. The `quiet` setting in `--config` does the same;
  `RUST_LOG` wins over all three.

The mount runs in the foreground.

How it behaves:

- Change feed: the mount keeps one websocket to the server (`GET /v1/feed`) and subscribes
  the folders it uses (a lookup, `stat`, open, read or write uses the folder that holds the
  path; a listing uses the folder itself), at most 2,000, each until 20 s after its last use.
  The server takes only folders the token can see; a missing or unreadable folder stays on
  the 1 s rule and is tried again at a use a second or more later (a folder made through the
  mount reaches the server when something in it is saved).
  The server sends a line for each change in them and a cursor about every 250 ms. The
  cursor says how old its snapshot is when it is written, after any wait on the server; the
  mount adds the longest time it may have spent on the network (its largest recent ping
  round trip, or a ping still unanswered), so a trusted answer is at most about 1 s old. While
  the cursor keeps arriving, a subscribed folder answers lookups, `stat`s, "not found" and `ls`
  from the mount's cache with no request, and a change made by another mount or an API
  client still shows within about 1 s: its line updates or drops what the mount holds and the
  kernel's cached name. An access change (a grant, a revoke, an anchor added or removed) or a
  link change ends every subscription below it (the server confirms only folders a token can
  see, so it names only paths the token knows), so newly readable files show within about
  1 s too. A token learns when such a change happens above a folder it can see, never what
  it hides; an access edit high up makes the mounts below list again on their next use. A link's
  entry, and folders at or below a link, stay on the 1 s rule. Without a feed (the server
  refuses it, or the connection is lost) every answer falls back to the 1 s rule within 1 s;
  the mount reconnects (a random 0–1 s, then 1 s doubling to 30 s) and catches up. The mount
  pings the server every 5 s; a connection silent for 10 s (a cut with no close) is given up.
  After a silent end, a 1011 close (the server keeps failing on this token's lines) or a 1008
  close (the token expired) the backoff keeps doubling, plus a random 0–1 s, instead of
  starting over. A "not found" the feed keeps is cached by the kernel only while the feed's
  trust lasts. When the
  server sends `start_over` (it lost its place, for example after repeated failed checks),
  the mount drops its trust and subscribes again after a random 0–1 s; folders are listed
  again only when used. No setting turns the feed off.
- Names and attributes are cached for 1 s (longer in a subscribed folder, see above), folder
  listings are fetched on every `opendir` (except in a subscribed folder the feed keeps up to
  date), and file content is cached on disk, validated by the file's ETag. Files
  larger than 8 MiB are read with ranged requests instead of being fetched whole, and
  cached by chunk: 1 MiB ranges of the file's 4 MiB chunks, keyed by chunk id. Opening
  such a file fetches nothing; its first read fetches the file's manifest (which chunk
  holds which bytes) once per version. A range of a chunk another mount's save did not
  change is never downloaded again, so re-reading a large file after a small change
  elsewhere fetches only the changed chunk. This mount's own save of a large file leaves
  the ranges it holds in the cache. A sequential reader keeps four ranges fetched ahead
  (`read_ahead_ranges`). A file that grows past 8 MiB just before it is opened is still
  read by ranges, never downloaded whole. If another writer saves a new version of a
  large file while it is open, reads fail rather than mix versions: `EIO` for ordinary
  (page-cached) reads, since the kernel reports any failed page read as `EIO`, and `ESTALE` for `O_DIRECT`
  reads. The conflict is listed in `/.mindmount/errors`; opening the file again reads the
  new version.
- Opening a file for writing downloads nothing (one metadata lookup), however large it is.
  The file's write buffer holds only what was written or read: a read of a part not held (a
  hole) fetches it first as 1 MiB ranges of the version the buffer started from (from the
  content cache when it has them; the first hole read fetches the file's manifest), never
  over written bytes. If another writer replaced that
  version, the read fails with `ESTALE` and the buffer is lost, as a lost save is. Handles
  that read it through this mount's write buffer (opened while it is being written) share
  it, so one's save never makes another's reads fail; a read-only handle opened before the
  file was opened for writing stays on its own version and reads `ESTALE` after this mount's
  save. Before this mount deletes or renames over a file being written here that a handle
  reads, it fetches the file's holes, so that handle keeps reading it.
- A change to a file over the inline limit is sent as a delta write (`PATCH`): an append or
  writes at offsets (`>>`, `dd conv=notrunc`, a database) send about the bytes written, with
  nothing downloaded; a rewrite of the whole file (`O_TRUNC`, as an editor or an agent
  saves) sends a librsync delta against the version this mount read or saved, when every
  range of it is still in the content cache. A new file, a file within the inline limit, a delta of half
  the file or more, and a rewrite of a file not read here send the whole file. Full uploads
  and rewrites carry the expected content hash; a delta the server refuses with
  `422 content_mismatch` is a mount bug: the save fails with `EIO` and the error is listed in `/.mindmount/errors`. A delta of more than
  65,536 `COPY` commands is never sent: the file goes whole (`422 delta_too_complex` from the
  server is answered the same way).
- Folder prefetch: when a program probes names that are not there (a package manager looking for
  files), the second miss in a folder within 1 s lists the folder once (one page of up to 1,000
  names) instead of asking the server about each name. For 1 s the listing answers lookups in
  that folder, found or not found; the mount's own changes always win, and a failed listing is
  never taken as "not found". A name another mount or an API client creates (or deletes) can take up to 1 s to show to a lookup
  in a folder this mount just listed; an `ls` of the folder shows it at once, unless a recursive
  walk is in progress.
- A listing that answers `404` (nothing visible at or below the folder) answers every name in it "not found" for 1 s.
- The first miss in a folder this mount made lists it at once, and `mkdir` takes a name a recent listing lacks as free, with no `stat`.
- A `404` from `stat` is kept for 1 s like a found record, so the checks right after a lookup send no second `stat`; a lookup it answers is cached by the kernel only for the time it has left.
- During `rm -r`, a folder's attributes come from its record (less than 1 s old) through this mount's deletes below it: about one `stat` per folder per second.
- A recursive read does not start while this mount has a delete queued or in flight at or below its root.
  Every `opendir` counts toward the walk, also one a kept listing answers, so a walk is
  recognised before its first delete even when its upper folders answer from kept listings.
  A walk over an unchanged kept tree sends no request: a kept listing starts the read only
  after this mount added something below the walk's root.
- Saves are grouped. Written data is queued on `close`, and `close()` of a queued new file returns
  before the save, while `close()` of an edited file waits for its save and fails with `ESTALE` if another mount saved first; a file saved directly (see below: over the inline limit, a
  replay) still waits and returns its own error. A file only created or truncated is queued at its last release (see
  below). A closed file waiting in the queue keeps its content in memory, so the files the
  queue holds use no open files in the mount process; that memory is at most about three full
  batches, about 192 MiB (direct saves of files over the inline limit are not counted; each
  holds its own upload body). The mount sends the queue as one batch request (`POST /v1/batch`) once
  `group_commit_window_ms` (10 ms) has passed since the first entry, or when 1,000 entries or
  64 MiB are waiting, with one batch in flight at a time. `unlink` of a file is queued the
  same way, from the mount's record of the file whatever its age (no `stat` first), and hides
  the name at once, so `rm -r` of a large tree sends a few batches, not a
  request per file, and its `rmdir` answers locally. If the file changed on another mount since the
  record, the server refuses the delete: a line goes to `/.mindmount/errors` and the file shows
  again. `fsync` (on any descriptor, so `sync F`
  works) sends the queue, waits, and saves directly what the queue does not take; a rename, a truncate of a closed file and an `rmdir` that cannot answer
  locally first send the queue and wait for the answer. A file the batch cannot carry (over the
  tenant's inline limit, 256 KiB by default) is saved directly.
  Saves are conditional on the version this mount
  last read or saved for the file (else the version current when it was opened for
  writing). If someone else changed the file since, the save fails with `ESTALE` and the
  problem is listed in `/.mindmount/errors` (operation `save`, `delete`, or `create` for a
  lost exclusive create). For a new file's queued save, an error reaches `close` only for a descriptor
  opened before the failure, and once; otherwise the next `fsync` of the file reports it. There are no conflict
  copies.
- `cp a b` (coreutils 9.0+; also Node `fs.copyFile` and Python 3.14 `shutil`) copies a whole
  file by reference with `copy_file_range`: one request, no bytes sent or downloaded, for any
  file up to about 4 GiB. The source's unsaved edits are saved first, and `cp` over an
  existing file replaces the version it truncated. Any other copy call (an offset, part of a
  file), or a copy the server refuses (the source changed or is gone), is copied by the
  kernel through read and write. A copy whose answer is lost may have landed: `cp` then
  fails with `EIO` (a `save` line in `/.mindmount/errors`) and the mount saves nothing over
  the destination; check it and copy again.
- Within one mount, a reader sees writes that are not saved yet.
- A file replaced by a folder (or the reverse) on another client shows as the new kind;
  descriptors already open on the old file keep reading it and save nothing. A folder made
  or a file created in this mount and not saved yet keeps its kind instead, and so does a
  folder with such a file below it: its save then fails with an error rather than losing
  the data. The unsaved file stays readable by name: copy it elsewhere (`cp`) and close it
  to save its contents. Once the file is closed, the folder shows the server's file.
- The `mtime` and `ctime` of a change that waits for its save are the local change time.
  This mount keeps that time for the version it saved, until a rename, which shows the
  server's time of the move. Other mounts, and this mount after a restart, show the
  server's time, so `mtime` can differ across mounts and moves once on remount.
- A folder's `mtime` and `ctime` are the time of this mount's last create, delete, rename,
  `mkdir` or `rmdir` in it (or of its own `mkdir`) when that is later than the server's; the
  server gives a folder that exists only through its files no time. A queued save landing
  does not change it.
- `echo two > f` saves once, and `cat a > b` of a file on the mount is one copy request with no bytes uploaded. A file changed only by `O_TRUNC`, a plain
  create or a `truncate` (`touch`, `: > f`) is saved when its last descriptor is
  released, just after `close()` returns. Other mounts and API clients do not see the file
  until its batch is answered (not while another descriptor keeps it open). `>>` onto a file
  over the inline limit sends one delta of the new bytes; onto a smaller file it reads the
  file (from the cache, or one ranged read) and saves it whole in a batch.
- Exclusive create (`O_EXCL`): a name on `immediate_claim_names` (default `["*.lock"]`) claims
  the name on the server at once with an empty file, and `EEXIST` if it exists, so lock files
  stay exclusive across machines. Any other name is created locally and sent once with
  "must not exist"; a name another machine created in the meantime makes that save fail with
  `ESTALE` (an errors line, operation `create`).
- A folder made with `mkdir` answers "not found" for names it does not know for
  `negative_ttl_ms`, with no request; listing it ends that. Files another machine writes
  inside show within about 1 s.
- After a lost answer (timeout, dropped connection, `5xx`) the queued saves and deletes keep
  their idempotency keys and are sent again in the background (100 ms, doubling, up to 5 s),
  so a save is never applied twice. A direct save keeps its key, its kind and its
  `?manifest` flag for the next `flush` or `fsync` (as it does when a `2xx` answer cannot be
  read): a lost `PATCH` is retried as a `PATCH`, and when the answer may be the
  earlier attempt's, one more save follows with a new key (so a lost answer costs about three
  times the change on the network). While one at or below a path is being retried, `rename`,
  `unlink` and `rmdir` of that path fail with `EIO` or `ETIMEDOUT` and change nothing. A batch
  that fails as a whole fails every `fsync` waiting on it, including that of a file still
  queued behind it. A batch the server refuses as a whole (`400`, or `413`) fails its files
  with `EIO`; they are not sent again by the mount, `fsync` returns `EIO` until the file is
  written again, and the errors line for a `413` says "the request body is over a limit on the
  path to the server (a proxy body-size limit?)". A `401` or `403` still refused after the
  mount reloads its token fails the batch's files the same way, with the error a single save
  would get: they are sent again only once written again. After the last close, unsaved
  written data that was never queued is discarded and listed in `/.mindmount/errors`.
- Renaming a file over another is a save of the file it replaces, so an editor that saves through a
  temp file keeps the file's history, links and ACL. Until the rename, the temp file has the
  folder's ACL. A program that first renames the old
  file to a backup name, or deletes it, makes a new file: its history starts again, and it has its
  folder's ACL. For files
  such a program writes, set the ACL on the folder.
- A save or create inside a folder being renamed waits for the rename and lands under the
  new name.
- Empty folders exist only in the mount until a file is written inside them.
- Links appear as symlinks. They cannot be created through the mount. A link whose target
  is outside the mount root (`--root`) reads as `[../…/].mindmount/outside-root/<target>`,
  which never resolves, so it can never reach a file on the host.
- Of a file's mode only "executable" is stored; see [Executable files](#executable-files).
- Some names are rejected when creating a path below the mount root and return `EPERM`:
  `__pycache__`, `.tox`, `.mypy_cache`, `.pytest_cache`, `.cache`, `*.swp`, `*.swo`,
  `*~`, `.#*` and `4913`. `node_modules`, `.venv`, `venv`, `target` and `.git` are allowed. Replace
  the list with `rejected_names`.
- A reverse proxy in front of the server must let a request body of at least 72 MiB through
  (nginx: `client_max_body_size 72m;`, its default is 1 MiB), or large batches fail with `413`
  (see [Production setup](production.md#production-setup)).

## The status folder

`/.mindmount/` at the mount root is virtual and read-only. It is not shown in listings or
`grep -r`, and a server entry with that name at the mount root is hidden.

- `status`: `key: value` lines: server, root, read-only, `reachable`, last success, last
  error, token expiry, dirty buffers, `queued: <entries>` (saves and deletes waiting for the
  next batch), `batch in flight: <items or 0>`, cache usage and request counts. `reachable` is
  `unknown` before the first request, then `yes` or `no`. Reading the file fails if the
  mount process is gone, so it works as a health check (an empty folder does not). The
  change feed adds five lines:
  - `feed: connected`, `reconnecting` or `refused` (the server answered the last attempt
    `503`: draining, full, or serving no feeds);
  - `feed folders: N`, the folders subscribed;
  - `feed cursor age: N ms`, since the last cursor's snapshot as trust counts it, the
    longest network time included (`none` before the first);
  - `answers trusted by feed: N`, answers used past the 1 s freshness because the feed kept
    them;
  - `repeat requests in subscribed folders: N`, `stat`s and listings for a path whose answer
    the mount held, in a confirmed folder.
- `errors`: the last 100 problems, one line each (time, operation, path, error, detail),
  such as saves lost to `ESTALE`. The same lines go to the mount's log (standard
  output).
- `df` and other free-space checks see a synthetic 1 TiB, all free.

## Shutdown

This is the FUSE backend. The NFS backend unmounts, then saves every file with unsaved writes within the same deadline; see [The mount on macOS](macos.md#install-and-mount).

On `SIGTERM` or `SIGINT` the mount first lazily detaches itself (new opens stop; files
that are open still save when they are closed), then sends the queue, batch after batch, and
uploads every other dirty buffer at once within `shutdown_flush_deadline_secs`, and logs any
it could not save (entries still queued, and files whose batch was refused, included), then waits up to
5 s for the FUSE session to end. If processes still hold the mount, it saves (or logs as
not saved) the writes they made since, within at most 2 s, and exits regardless. A second
`SIGTERM` or `SIGINT` during this stops the mount at once: it logs how many buffers were not
saved and exits with status 1. A batch still in flight when the deadline passes is reported
as not saved, yet the server may still apply it after the report. The whole shutdown takes at
most `shutdown_flush_deadline_secs` plus 5 s. If someone unmounts it instead, every file was
already closed: written data its own close did not save was discarded and listed in
`/.mindmount/errors`, so there is nothing left to save and the mount exits.

## Executable files

`chmod +x run.sh` makes a file executable, for every mount and every user who can read it.
`git checkout`, `cp`, compilers and `sed -i` keep the flag as on a local disk.

- The server stores one flag per file. The owner's `x` bit sets it, so `chmod 700` shows as
  `rwxr-xr-x`. Other mode bits, and `chmod` on a folder, succeed and change nothing.
- **A program runs as the user who starts it.** Setuid and setgid bits are never stored or
  shown, and the mount is `nosuid`.
- `chmod +x` needs write access to the file (`EACCES`), and fails on a `--read-only` mount
  (`EROFS`).
- The flag is shared: a script that one agent makes executable runs on every machine, as
  whoever starts it there. Do not run files that agents can write as root. `--no-exec` refuses
  `./run.sh` on one machine.
- With `--no-exec`, `git status` shows executable scripts as changed;
  `git config core.fileMode false` stops that.

## Mount settings

The `--config` TOML file may set any of these keys; leave out the ones you do not need.
Unknown keys are an error.

| Key | Default | Meaning |
|---|---|---|
| `attr_ttl_ms` | `1000` | How long the kernel caches attributes and names (must be above 0) |
| `negative_ttl_ms` | `1000` | How long the kernel caches "not found" after a real `404`, and how long a new folder answers "not found" itself |
| `metadata_freshness_ms` | `1000` | How long a file's metadata record is trusted without the change feed, and how long after the feed's last cursor it stays trusted with it (must be above 0) |
| `cache_capacity_bytes` | `1073741824` | Size limit of the on-disk content cache |
| `whole_file_max_bytes` | `8388608` | Files up to this size are fetched whole; larger ones by ranges |
| `read_ahead_ranges` | `4` | 1 MiB ranges fetched ahead of a sequential reader of a large file (0: none) |
| `max_in_flight` | `64` | Requests to the server at the same time |
| `shutdown_flush_deadline_secs` | `20` | Time allowed to upload dirty buffers at shutdown |
| `group_commit_window_ms` | `10` | How long saves wait in the queue before they are sent as one batch; `0` sends as soon as no batch is in flight |
| `immediate_claim_names` | `["*.lock"]` | Name patterns (globs) whose exclusive create claims the name on the server at once |
| `rejected_names` | the list above | Name patterns (globs) refused with `EPERM` |
| `quiet` | `false` | Hide the mount's start, stop and save-report lines |
| `local_only_names` | empty on `fuse`; on `nfs` `.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`, `.apdisk`, `.VolumeIcon.icns` | Name patterns (globs) whose new entries stay on this mount only: never sent to the server, gone when the mount stops |
| `nfs_save_idle_ms` | `1000` | `nfs` only: how long a file must have had no write before it is saved (must be above 0) |

On `nfs`, `attr_ttl_ms` also sets the NFS client's attribute cache, rounded up to whole seconds.

A TTL of 0 is refused: it turned `ls -l` on 20,000 entries into 100,000 requests.

## Limitations

- The mount keeps an inode and a small per-file entry for every path it has seen until it
  exits (FUSE `forget` is not honoured), so a long-running mount over a large tree grows
  slowly.
- Renaming a folder with more than `limits.max_subtree_nodes` (100000) nodes fails with `EFBIG`.
- Ctrl-C does not interrupt a hung request: `fuser` 0.18 does not handle `FUSE_INTERRUPT`,
  so the request ends at its timeout. `SIGKILL` works at once.
- Shared writable `mmap` works when the program writes through the mapping and then
  closes the file or calls `msync` (`fsx` with mmap operations passes). A write through
  a mapping after the file's last descriptor was closed, with no `msync`, is not
  uploaded: it is discarded when the mapping goes away and listed in `/.mindmount/errors`.
- Hard links, symlink creation, special files, owners and modes (except "executable") are not
  supported.
- A mount does not tell its processes apart for conflicts: one mount, one actor.
- A create inside an empty folder that a rename is replacing is not held back (only the
  rename's source is).
- Server folders are implicit. A folder the mount empties itself (`rm`, `mv` of its last
  entry) stays as an empty folder in that mount only, like one made by `mkdir`: other
  mounts do not see it and a restart forgets it. A folder emptied by another client or
  mount vanishes, so a process working inside it gets `ENOENT`, unless this mount
  removed something from it earlier and has not seen it on the server since (then it is
  kept as well).
- An empty folder this mount keeps or made with `mkdir` shows only this mount's entries
  until a listing of its parent shows it, or a lookup finds an entry below it (that folder
  and every local folder above it); from then on it is listed from the server.
- Right after `ftruncate`, `stat` can still show the attributes from before it; the new
  times show once the 1 s attribute cache expires.
- A read of a part of an open file not held locally fails with `ESTALE` once another writer
  replaced the version it started from, also for a read-write handle that changed nothing
  (SQLite reading a database another agent writes): reopen the file. Several SQLite writers
  on one database across mounts are not supported.
- A write-only open after another writer's change shows the old version through the buffer
  (its content and size) until its save fails with `ESTALE`.
- A rewrite is sent whole when the file was not read through this mount, when one of its
  ranges was evicted from the cache before the `O_TRUNC`, or when it is rewritten in place
  without truncation.
- Files of 8 MiB or less are cached by version: after a small change by another mount, the
  next read downloads such a file whole again (at most 8 MiB).
- A file over about 4 GiB is copied through read and write (a full upload), not by
  reference: one `copy_file_range` reply cannot carry its size. git, rsync and Python 3.13
  and older always write their copies.
- A save of a large file writes only the 4 MiB chunks it touches. A database committing in one
  place costs about one chunk, but writes scattered over a file rewrite every block they touch
  (256 random 4 KiB writes into 1 GiB touch about 162 of its 256 blocks, about 650 MiB of
  object storage, none of it sent by the mount), and an insert near the top of a file rewrites
  every later block.
