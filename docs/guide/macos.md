# The mount on macOS

Back to the [docs index](README.md). The mount itself is described in [The mount](mount.md);
this page is what differs on a Mac.

On macOS `mindmount mount` runs a small NFS server inside the `mindmount` process, on
`127.0.0.1`, and mounts it with the `mount_nfs` that ships with macOS. It needs no kernel
extension, no `sudo` and nothing else installed. The same NFS code runs on Linux with
`--backend nfs` (the [backend](../glossary.md) is FUSE by default there), where the test
suite exercises it in containers. The server and the CLI run on a Mac as before.

## Install and mount

Download the release for your Mac (`aarch64-apple-darwin` for Apple silicon,
`x86_64-apple-darwin` for Intel), check it and mount:

```
target=aarch64-apple-darwin
base=https://github.com/mindmount-ai/mindmount/releases/latest/download
curl -fL -O "$base/mindmount-$target.tar.gz" -O "$base/SHA256SUMS"
shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf "mindmount-$target.tar.gz"
sudo install "mindmount-$target/mindmount" /usr/local/bin/
mindmount --version
mkdir -p ~/work/fs
mindmount mount ~/work/fs --server http://localhost:7070 --token-file ~/.mindmount/token
```

The binary is not signed or notarized yet: Gatekeeper blocks a browser download, but not one
made with `curl`. If you used a browser, run `xattr -d com.apple.quarantine ./mindmount` on
the unpacked binary first. To build from source instead, see [Contributing](../../CONTRIBUTING.md)
(`cargo build --release -p mindmount-cli`).

- On macOS the backend defaults to `nfs`. `--backend fuse` exits with "the FUSE backend is
  Linux only; macOS uses --backend nfs".
- The mount point must be a folder you own; the command checks this first. Every other
  flag and setting means what it means on [the mount page](mount.md).
- `--cache-dir` defaults to `~/Library/Caches/mindmount` (a non-root user cannot write
  `/var/cache`).
- The mount shows in Finder like any volume.
- The mount is open to every user and program on the Mac, whatever the permissions of the folder it
  is in, and the server sees all of them as the mount's token. If Alice mounts with her token, Bob,
  logged in on the same Mac, can read and change what she can. Mount only on a Mac that you alone
  use, or use a token that can reach only what everyone on that Mac may use.
- It runs in the foreground. Stop it with Ctrl-C, `SIGTERM` or `umount ~/work/fs`; it saves
  what is left and exits. If a program still has a file open in the mount, `umount` fails
  with "busy": the command says so and keeps serving until the program closes it or you
  press Ctrl-C again. A second Ctrl-C forces the unmount and exits with status 1; pages the
  system had not sent yet are lost, and the log says so.
- A mount left behind by a dead `mindmount` process is unmounted on the next start.
- At start the mount raises its own open-files limit (macOS gives a Terminal process 256)
  as far as macOS allows, and logs the new limit: it keeps each file it serves open for
  1 s after the last request, and `git clone` or `npm install` touches more than 256 files
  a second. If you still see "too many open files" in the log, programs got `EIO`.
- If the mount's NFS server stops on its own, the mount logs it, unmounts and saves as at
  Ctrl-C, and exits with status 1.

If the first `ls` of the mount hangs, macOS is waiting for its network-volume privacy
approval: give the terminal app Full Disk Access in System Settings, under Privacy and
Security.

## What differs from Linux

**Saves happen after a pause, not at `close`.** NFS has no open or close, so the mount saves
a file when it has had no `WRITE` for 1 s (the `nfs_save_idle_ms` setting). Consequences:

- `close()` and `fsync()` never report a save error, because the client sends no commit. A
  refused save shows only in `/.mindmount/errors` and the log.
- A writer that pauses for more than 1 s, or is slower than about 1 MiB/s, makes one
  version per gap. Measured on the Linux NFS mount: 4 MiB written at 512 KiB/s (8 s) made 2
  versions on the server. Ordinary tools (an editor save, `cp`, `git`) write in one burst
  and make one.
- A rename saves the file first, so `write tmp; rename tmp target` still saves the content
  and then renames.

**Freshness.** A change made through the API or another mount shows within about 1 s plus
the change feed's delay: the feed keeps the mount's own caches current, and the NFS client
keeps attributes and names for 1 s (`attr_ttl_ms`, rounded up to whole seconds). Measured in
the Linux end-to-end runs: 0.16 to 0.31 s. The kernel cannot be told to drop a name early; it looks
at a folder again when the folder's time changes. While the change feed vouches for a
folder, its time changes only when its names change (here or elsewhere). When it does not
(the first use of a folder, a folder not used for about 20 s, or the feed is down), the
folder shows the current second as its time, so the client keeps looking. Tools that
compare folder times may then see a change that did not happen: GNU `tar` of such a tree can
report "file changed as we read it" and exit 1; run it again, or pass
`--warning=no-file-changed`. `make` with a folder as a prerequisite and `find -newer` can see
the same.
`negative_ttl_ms` has no effect: the client keeps "not found" for the same 1 s.

**A dead mount shows as `EIO`.** The mount waits 60 s per try, twice, before NFS gives up.
When the mount process dies, programs using the mount fail with `EIO` after that wait:
180.5 s (about 3 minutes), measured on Linux in Docker with the same options. On macOS
the first `macos-smoke` run measured 10.6 s, with `ETIMEDOUT` ("Operation timed out")
rather than `EIO`. A mount process that is stuck but keeps its port open was not measured. The same wait applies to a program still
inside the mount after you stopped it (on Linux with FUSE it gets `ENOTCONN` at once).
Stop the mount with Ctrl-C or `umount`, not by killing it.

**Local-only names.** macOS writes `.DS_Store`, `._*` (extended attributes and Finder
data), `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`, `.apdisk` and
`.VolumeIcon.icns` into folders it browses. The mount keeps these on your Mac only, in its
own work folder: they appear in listings of this mount, make no request to the server and
never reach other machines. They are removed when the mount stops, so Finder tags, icon
views and other `._*` data are lost on unmount. A folder renamed on another machine loses
them too (here the rename is seen as the old folder gone), a folder renamed on this mount
keeps them. Change the list with `local_only_names` (see [Mount settings](mount.md#mount-settings)).

- There are no extended attributes: macOS keeps them in `._*` files, which stay local.
- Moving a file between a local-only name and an ordinary one (`._a` to `a`) fails with
  `EXDEV`, so `mv` and Finder copy and then delete.
- A server entry with such a name (an API user stored a `.DS_Store`) stays visible and can
  be deleted, but cannot be written or renamed (`EPERM`). When it appears next to a local
  entry of the same name, the server's wins.
- `rejected_names` still apply and win over `local_only_names`. `--read-only` and the
  `/.mindmount` folder stay read-only for local-only names too.

**`.nfs` names are the client's.** When a program deletes a file it still has open, the
NFS client renames it to `.nfs` followed by hex digits and removes that name at the last
close. The mount treats that rename as the delete it is: nothing of such a file reaches the
server. So a file you `mv` to a name of that form is deleted.

**Locks, links and modes.** File locks (`flock`, `fcntl`) are local to your machine, as on
Linux. Symlinks cannot be created. `chmod +x` works as on Linux
(see [Executable files](mount.md#executable-files)). Strict POSIX details
(change times, modes, ownership) do not match FUSE; there is no pjdfstest pass list for NFS.
`--uid` and `--gid` show as plain numbers when no local user has them.

**Unicode names.** Names are passed as the client sends them. macOS may send decomposed
characters where Linux tools send composed ones, so `café` made on a Mac and on Linux can be
two names. The mount does not normalise them.

## Tools

- **npm:** `npm install` needs `--no-bin-links` (links cannot be created), as on Linux. A
  package that unpacks a folder named like a rejected name (`.cache`, `__pycache__`) fails
  with `EPERM`; set `rejected_names` to the list in `docker/mount-bench/mount.toml`, which
  drops the default `.cache` entry. Measured on the Linux NFS mount: an offline `npm ci` of the
  benchmark's lockfile took 33 s.
- **git:** `git clone` and `git status` in the mount are checked by the Linux end-to-end workloads.
