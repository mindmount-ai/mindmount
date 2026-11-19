# macOS Mount Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `mindmount mount <dir> --backend nfs` serves the mount through an NFSv3 server inside
the process on `127.0.0.1`, mounted with the system's NFS client: the default on macOS, a
tested option on Linux.

**Architecture:** The `nfsserve` crate is vendored as `crates/mindmount-nfs` and owned by us.
A new backend in `crates/mindmount-mount/src/nfs/` implements its `NFSFileSystem` trait over
the existing `MountCore`, making up the open handles NFS lacks (write and read sessions) and
paging listings from snapshots. The core gains local-only names. A runner binds the server,
runs `mount_nfs` / `mount -t nfs`, and shuts down in the FUSE runner's order. The work starts
with a proof that decides whether it goes on.

**Tech Stack:** Rust (tokio, async-trait, clap, globset), the vendored NFSv3 server, Docker
compose and pytest for the e2e, GitHub Actions (`macos-latest`) for the macOS smoke test.

**Spec:** `docs/specs/2026-11-19-macos-mount.md` (issue #69). Read it before any task; its
sections are referred to below as "spec §Name". The mount spec
(`docs/specs/2026-10-24-mindmount-mount-design.md`) explains the core.

## Global Constraints

- **Task 1 is the proof (owner decision 8). If any pass criterion of Task 1 fails, stop: commit
  nothing more, and report to the team lead with the evidence. The owner re-scopes. The
  read-mostly local sync is a different product and is not a fallback.**
- **Never mount on a macOS host.** Every mount in this plan runs in a Linux container (the
  proof, the e2e) or on a hosted CI runner (the macOS smoke job). No `mount`, `mount_nfs` or
  `mount -t nfs` on the development box outside a container.
- Vendored code keeps upstream's `LICENSE` verbatim (BSD-3-Clause, "Copyright (c) 2023,
  XetData", "Copyright (c) 2025, Hugging Face"). `VENDORED.md` names the upstream repository
  and commit only.
- Defaults (spec §Settings, §Mount options): `nfs_save_idle_ms = 1000` (above 0);
  `local_only_names` on `nfs` = `[".DS_Store", "._*", ".Spotlight-V100", ".Trashes",
  ".fseventsd", ".TemporaryItems", ".apdisk", ".VolumeIcon.icns"]`, on `fuse` = `[]`; NFS
  options `vers=3,tcp,port=P,mountport=P,soft,timeo=600,retrans=2,actimeo=<ceil(attr_ttl s)>,
  rsize=1048576,wsize=1048576`, plus `locallocks` (macOS) or `nolock,noacl` (Linux), plus
  `rdonly` (macOS) or `ro` (Linux) with `--read-only`.
- `--backend` defaults: `fuse` on Linux, `nfs` on macOS. macOS refusal text: `the FUSE backend
  is Linux only; macOS uses --backend nfs`. `--cache-dir` default on macOS:
  `~/Library/Caches/mindmount`.
- No size limit on saves (a "Needs your call" item): keep one function where a session decides
  to save, so a cap is one setting plus one check.
- No compat code, no aliases, no fallbacks for old behaviour. No item codes, no time estimates,
  no email addresses, no credentials in code or logs. Tracked files never mention the internal
  product notes folder.
- New internal terms (backend, local-only name, write session, read session) go into
  `docs/glossary.md` (Task 10); use them in code comments from the start.
- Box: 2 vCPUs. One `cargo build`/`cargo test`/`docker build` at a time across all agents. Run
  long commands in the background and wait for the completion notice (or `kill -0 <pid>`);
  never `until ! pgrep -f` loops. Docker: throwaway compose projects, `down -v` by project,
  never a global prune; `paperclip-*` containers are not ours; do not touch
  `.worktrees/speed-measure`.
- Tests: `cargo test -p mindmount-mount --test it nfs_` style filters while building; once per
  task the whole `it` binary of each crate changed; `cargo test --workspace` and
  `docker/mount-e2e/run.sh` once in Task 11.
- Commits: `type(scope): what changed`, staged by explicit path, ending with the
  `Co-Authored-By` line Claude Code provides. Never `git add -A`, never a bare `git stash`.
  Never push unless the team lead says so (Task 1's optional macOS run needs that go-ahead).

## Review Focus

1. **A write to a file another mount changed meanwhile.** A partial `WRITE` over a newer save
   must be refused (`ESTALE` into `/.mindmount/errors`), never overwrite it. Task 6's
   `nfs_write_over_a_newer_save_is_refused` pins it (write sessions open write-only).
2. **An editor save while the old file is still being read.** `write tmp; rename tmp target`
   while a read session on `target` is open must leave the new content on the server and the
   next `READ` of `target` must return it. Task 6's
   `nfs_rename_over_a_read_file_serves_the_new_content` pins it.
3. **`git` writing `index.lock`, then renaming it, inside one idle time.** The save must
   happen before the rename, and the server must hold `index` with the content, no
   `index.lock`. Task 6's `nfs_save_happens_before_rename` pins it; the e2e `git commit`
   checks it end to end.
4. **A temp file deleted while open and still written** (`tmpfile()`, SQLite journals). Nothing
   may reach the server. Task 6's `nfs_deleted_open_file_never_uploads` pins it.
5. **A large folder listed while it changes.** No entry may be listed twice when nothing
   changes, and a listing must finish when its snapshot expired. Task 5's
   `nfs_listing_resumes_after_its_snapshot_expired` and
   `nfs_listing_larger_than_a_page_is_complete` pin it.

---

## File map

| Area | Files |
|---|---|
| Vendored server | `crates/mindmount-nfs/` (new: `Cargo.toml`, `LICENSE`, `VENDORED.md`, `src/**`) |
| Settings | `crates/mindmount-mount/src/config.rs`, `src/names.rs` |
| Local-only names | `crates/mindmount-mount/src/inodes.rs`, `src/core/local_only.rs` (new), `src/core/{mod,lookup,dir,namespace,read}.rs`, `src/core/write/{open,mod}.rs`, `src/feed/` (only where a line drops an inode) |
| NFS backend | `crates/mindmount-mount/src/nfs/{mod,errors,attrs,listings,sessions,adapter,options,mount_table,runner}.rs` (new), `src/lib.rs`, `Cargo.toml` |
| CLI | `crates/mindmount-cli/{Cargo.toml,src/main.rs,src/mount.rs}` |
| Core tests | `crates/mindmount-mount/tests/it/{local_only,nfs_read,nfs_write}.rs` (new), `tests/it/main.rs`, `tests/common/mod.rs` |
| E2e | `Dockerfile` (new `mount-nfs` stage), `docker/mount-e2e/{docker-compose.yaml,runner.Dockerfile,run.sh,nfs.toml}`, `docker/mount-e2e/tests/test_nfs.py` (new) |
| macOS CI | `.github/workflows/macos-smoke.yml` (new), `.github/scripts/macos-smoke.sh` (new) |
| Docs | `docs/guide/{macos,mount,README}.md`, `docs/specs/2026-10-24-mindmount-mount-design.md`, `docs/specs/2026-11-19-macos-mount.md` (Evidence), `docs/glossary.md`, `README.md`, `AGENTS.md` (commands, crate table) |

`src/` alone below means `crates/mindmount-mount/src/`.

---

### Task 1: The proof (owner decision 8) — a failure stops the work

**Files:**
- Create: `crates/mindmount-nfs/` (verbatim copy only, commit 1 of the crate)
- Modify: `docs/specs/2026-11-19-macos-mount.md` (§Evidence: the proof's results)
- Scratch only, never committed: the proof's Dockerfile and scripts, under the session
  scratchpad (`$SCRATCH/nfs-proof/`)

**Interfaces:**
- Produces: `crates/mindmount-nfs/` holding upstream verbatim (package still named `nfsserve`
  in this commit; Task 2 renames it), with `examples/mirrorfs.rs`.

- [ ] **Step 1: Vendor upstream verbatim.** Take `huggingface/nfsserve` at the commit `main`
  points to (`327b4553`, whose code equals the 0.11.0 release): copy `src/`,
  `examples/mirrorfs.rs`, `Cargo.toml`, `LICENSE`, `README.md` into `crates/mindmount-nfs/`.
  Write `VENDORED.md`: two lines, the repository URL and the full commit hash. Exclude the
  directory from the workspace for now (`exclude = ["crates/mindmount-nfs"]` in the root
  `Cargo.toml`, because `members = ["crates/*"]` would pull in upstream's lints and edition);
  Task 2 removes that line. Check `LICENSE` byte for byte against upstream.

- [ ] **Step 2: Commit the verbatim copy.**

```bash
git add Cargo.toml crates/mindmount-nfs
git commit -m "chore(nfs): vendor nfsserve verbatim from huggingface/nfsserve"
```

- [ ] **Step 3: Build the proof image (scratch).** A Debian trixie image with `rust:1.99.1`,
  `nfs-common`, `git`, `nodejs`, `npm`, `procps`; it builds the vendored crate's example
  (`cargo build --release --example mirrorfs --features demo` inside the image, from a copy of
  `crates/mindmount-nfs/`). Run the build in the background; nothing else builds meanwhile.

- [ ] **Step 4: Run the proof container.** `docker run --rm --cap-add SYS_ADMIN --security-opt
  apparmor:unconfined` (the FUSE sidecars' set). Inside: make `/srv/tree` with a few files and
  a 3,000-file folder; start `mirrorfs /srv/tree` (it prints its port; or bind `127.0.0.1:0` if
  the example allows it — record which); then
  `mount -t nfs -o vers=3,tcp,port=P,mountport=P,nolock,noacl,soft,timeo=600,retrans=2,actimeo=1,rsize=1048576,wsize=1048576 127.0.0.1:/ /mnt/proof`.
  If the mount fails with `EPERM`, retry once with `--privileged` and record that the e2e
  sidecar needs it and why. If it fails because the `nfs` module is not loaded and the kernel
  does not load it on demand, stop and ask the team lead before loading a module on the host.

- [ ] **Step 5: Run the workloads** in `/mnt/proof`, each with its exit code and time recorded:
  1. `ls -la` of the 3,000-file folder: exactly 3,000 names plus `.` and `..`, no duplicates
     (`ls -a | sort | uniq -d` prints nothing). If this fails only by duplicates or a loop, it
     is the known upstream `READDIR` paging bug: apply the smallest fix (pass the client's
     cookie to `readdir` in the `READDIR` handler, as `READDIRPLUS` does), commit it as
     `fix(nfs): READDIR pages from the client's cookie`, rebuild and rerun. That is not a
     proof failure.
  2. `git clone https://github.com/git/git-scm.com` (or another public repository of a few
     thousand files), then `git status` (clean), edit a file, `git add`, `git commit`,
     `git status` (clean), `git fsck`.
  3. Editor-style save: write `notes.md`; then write `.notes.md.tmp`, `fsync` it, `rename` it over
     `notes.md` (a short Python script with `os.fsync` and `os.replace`), read back and compare;
     check the file on the served folder `/srv/tree` has the new bytes.
  4. `npm init -y && npm install express typescript` from the registry; then
     `node -e "require('express')"` succeeds and `npx tsc --version` prints a version.
  5. Kill `mirrorfs` with the mount still in place; time `stat /mnt/proof` until it fails;
     record the error and the seconds. Then `umount -l /mnt/proof`.

- [ ] **Step 6: The macOS check, from sources.** Without a Mac: from Apple's open-source
  `mount_nfs` (`mount_nfs.c`, `mount_nfs.8`), the NFS client (`kext/nfs_vfsops.c`) and XNU
  (`bsd/vfs/vfs_syscalls.c`: `prepare_coveredvp`, `safedounmount`), write down whether a
  non-root user can mount `127.0.0.1:/` onto a folder they own, whether `resvport`,
  `noresvport` or `sudo` matter, and who may unmount. Cite file and function. The design's
  research found yes, nothing needed, the mounting user; confirm or correct it.

- [ ] **Step 7 (only if the team lead allows pushing a proof branch): one hosted macOS run.** A
  manual-dispatch workflow on a pushed proof branch builds `mirrorfs` on `macos-latest`, runs
  it as the runner user, `mount_nfs -o locallocks,vers=3,tcp,port=P,mountport=P,soft,timeo=600,retrans=2 127.0.0.1:/ ~/mnt`,
  then `ls`, write, read, then kills `mirrorfs` and times `stat ~/mnt` until it fails. Record
  the run URL and results. The branch and workflow are deleted afterwards; nothing of it is
  merged. Without the go-ahead, skip this step: the source check stands and the first
  `macos-smoke` run confirms it.

- [ ] **Step 8: Judge.** The proof passes when Step 4 mounts (with `SYS_ADMIN`, or
  `privileged` recorded), every workload in Step 5 (1)–(4) exits 0 with the stated checks,
  and Step 6 finds non-root mounting possible. Step 5 (5) is a measurement, not a criterion.
  **If any criterion fails: stop, commit nothing more, report the evidence to the team lead.**

- [ ] **Step 9: Record and commit.** Add a "Proof (date)" list to spec §Evidence: the mount
  command and privilege used, each workload's result and time, the time to `EIO` on Linux
  (and macOS if Step 7 ran), the macOS source check with citations. Update the spec's numbers
  where the measurement differs (the "about 6 minutes" lines).

```bash
git add docs/specs/2026-11-19-macos-mount.md   # plus crates/mindmount-nfs/src/nfs_handlers.rs if Step 5 (1) needed the fix
git commit -m "docs(spec): the NFS proof's results"
```

---

### Task 2: The vendored crate is ours: `mindmount-nfs`

**Files:**
- Modify: `Cargo.toml` (drop the `exclude`), `crates/mindmount-nfs/Cargo.toml`, `crates/mindmount-nfs/src/**`
- Delete: `crates/mindmount-nfs/examples/`, `README.md`, the `demo` feature and its
  optional dependencies, code only reachable from them, and Windows-only code paths
  (the `"auto"` 127.88.x.y bind)
- Test: unit tests inside `crates/mindmount-nfs/src/` (`#[cfg(test)]` modules)

**Interfaces:**
- Produces (used by Tasks 5–7):
  - package and lib `mindmount-nfs` / `mindmount_nfs`; `[lints] workspace = true`;
    `edition.workspace`, `rust-version.workspace`, `publish.workspace`; dependencies through
    `[workspace.dependencies]` where the workspace has them (`tokio`, `tracing`, `anyhow`).
  - the `NFSFileSystem` trait as upstream, except listings:
    `async fn readdir(&self, dirid: fileid3, cookie: u64, verifier: cookieverf3, max_entries: usize) -> Result<ReadDirResult, nfsstat3>`
    with `ReadDirResult { entries: Vec<DirEntry>, end: bool, verifier: cookieverf3 }` and
    `DirEntry { fileid: fileid3, name: filename3, attr: fattr3, cookie: u64 }`.
    `readdir_simple`, `DirEntrySimple`, `ReadDirSimpleResult` are deleted; both `READDIR`
    and `READDIRPLUS` call `readdir` and send each entry's own `cookie` and the result's
    `verifier`; the server never checks the verifier itself (the file system does).
  - `LINK` and `MKNOD` answer `NFS3ERR_PERM` (with the procedure's empty post-op attributes),
    not `PROC_UNAVAIL`.
  - `NFSTcpListener::handle_until(self, stop: impl Future<Output = ()> + Send) -> io::Result<()>`:
    accepts until `stop` completes, then stops accepting and returns; `handle_forever` is
    deleted.

- [ ] **Step 1: Write the failing tests** in the crate: a fake `NFSFileSystem` with 2,500
  entries driven through the `READDIR` and `READDIRPLUS` handlers with small `count` values:
  `readdir_pages_by_entry_cookie_until_end` (all 2,500 names once, in order, `eof` on the last
  page), `readdirplus_sends_the_file_systems_verifier`, `link_and_mknod_answer_perm`,
  `listener_stops_when_asked`.

- [ ] **Step 2: Run them; expected: compile errors or FAIL.**
  Run: `cargo test -p mindmount-nfs`

- [ ] **Step 3: Implement** the trait change, the handlers, the listener stop, the package
  rename, the deletions, and fix every workspace lint (`cargo clippy -p mindmount-nfs
  --all-targets -- -D warnings`): `try_from` instead of `as` casts; a targeted
  `#[allow(clippy::cast_possible_truncation)]` with a one-line reason only where the value is
  provably in range (an XDR length already checked). No crate-wide `allow`. Edition 2024
  fixes as the compiler asks.

- [ ] **Step 4: Run.** `cargo test -p mindmount-nfs` PASS; `cargo clippy -p mindmount-nfs
  --all-targets -- -D warnings` clean; `cargo fmt --all --check` clean; the CLI dependency
  check from `AGENTS.md` still passes (the crate is not yet a CLI dependency).

- [ ] **Step 5: Commit.** `git diff <verbatim commit> -- crates/mindmount-nfs` now shows all
  our changes.

```bash
git add Cargo.toml crates/mindmount-nfs
git commit -m "refactor(nfs): own the vendored server: workspace lints, listing cookies, stop, PERM for link"
```

---

### Task 3: Settings: backend, local-only names, idle time

**Files:**
- Modify: `src/config.rs`, `src/names.rs`, `src/lib.rs`
- Test: unit tests in `src/config.rs` and `src/names.rs`

**Interfaces:**
- Produces:
  - `pub enum Backend { Fuse, Nfs }` in `src/config.rs` (re-exported from the crate root),
    with `Backend::default_for_this_os() -> Backend` (`Nfs` on macOS, `Fuse` elsewhere).
  - `pub const DEFAULT_NFS_SAVE_IDLE: Duration = Duration::from_millis(1000);`
  - `pub const DEFAULT_LOCAL_ONLY_NAMES_NFS: &[&str]` (the eight globs above) in `src/names.rs`.
  - `MountConfig` gains `pub backend: Backend`, `pub local_only_names: NamePatterns`,
    `pub nfs_save_idle: Duration`. `MountConfig::new(root, cache_dir, owner)` keeps its
    signature and gives `Backend::Fuse`, empty `local_only_names`, the default idle.
    `pub fn use_backend(&mut self, backend: Backend)` sets `backend` and the backend's
    `local_only_names` default; the CLI calls it before `apply`.
  - `MountSettings` gains `local_only_names: Option<Vec<String>>` and
    `nfs_save_idle_ms: Option<u64>` (0 refused: `nfs_save_idle_ms must be greater than 0`).
    `ConfigError::RejectedNames` is renamed `ConfigError::NamePattern` (it now covers both
    lists).
  - `pub fn check_new_name(rejected, local_only, root, parent, name) -> NameCheck`, with a new
    `NameCheck::LocalOnly` returned when `name` or a folder segment below the root matches
    `local_only` and `rejected` does not (rejected wins).

- [ ] **Step 1: Write failing tests:** `use_backend_nfs_sets_the_macos_names`,
  `use_backend_fuse_keeps_local_only_empty`, `settings_override_local_only_names`,
  `zero_nfs_save_idle_is_refused`, `local_only_names_match_below_a_matching_folder`
  (`check(".Trashes/a/b", "x") == LocalOnly`), `rejected_wins_over_local_only`,
  `status_folder_stays_reserved_with_local_only_names`.
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --lib config:: names::`; expected FAIL.
- [ ] **Step 3: Implement** the types and fields above; update every `check_new_name` caller
  to pass `&config.local_only_names` (the core still treats `LocalOnly` as `Allowed` until
  Task 4, so behaviour does not change yet).
- [ ] **Step 4: Run** the unit tests (PASS) and `cargo test -p mindmount-mount --test it`
  (unchanged behaviour).
- [ ] **Step 5: Commit** `feat(mount): backend, local-only names and NFS idle settings`.

---

### Task 4: Local-only names in the core

**Files:**
- Create: `src/core/local_only.rs`
- Modify: `src/inodes.rs` (`Origin::LocalOnly`), `src/core/{mod,lookup,dir,namespace,read}.rs`,
  `src/core/write/{open,mod}.rs`, where the feed or a listing drops a folder's inodes
- Test: `crates/mindmount-mount/tests/it/local_only.rs` (new; add `mod local_only;` to
  `tests/it/main.rs`); a helper in `tests/common/mod.rs` that builds a core with
  `use_backend(Backend::Nfs)`

**Interfaces:**
- Consumes: Task 3's `NameCheck::LocalOnly`, `MountConfig::local_only_names`.
- Produces:
  - `Origin::LocalOnly` (an inode whose entry exists only in this mount, never uploaded).
  - `Handle::LocalOnly { ino: Ino, file: Arc<std::fs::File> }`: `read`, `write`, `setattr`
    (size), `flush`, `fsync`, `release` act on the file with no request; `flush`/`release`
    save nothing.
  - Content of a local-only file: `<work dir>/local/<ino>` (the folder made at `MountCore::new`,
    removed with the work folder). A local-only folder has no file on disk.
  - Behaviour (spec §Local-only names): `create`/`mkdir` of a `LocalOnly` name makes such an
    inode with no request; it shows in `readdir` of its folder on this mount; `lookup` finds
    it before asking the server; `rename` within local-only names is local; across the
    boundary `EXDEV`; `unlink`/`rmdir` local; `rmdir` of a server or local folder that holds
    local-only entries `ENOTEMPTY`; a server entry with a local-only name: `open` for writing,
    `setattr(size)` and `rename` into or out of it `EPERM`, `unlink` an ordinary server
    delete; a server entry that appears (lookup, listing, feed) with the name of a local-only
    inode drops the local-only inode and its file; a folder removed from the server drops its
    local-only children. `--read-only` refuses local-only creates with `EROFS`; the status
    folder stays read-only.

- [ ] **Step 1: Write the failing tests** in `tests/it/local_only.rs`, each against the test
  server with `RequestCounts` checks where "no request" is claimed:
  `ds_store_is_created_read_and_listed_without_a_request`,
  `appledouble_file_is_never_uploaded` (write `._a`, flush, release, `send_queue_and_wait`; the
  server has no `._a`), `trashes_folder_and_its_children_are_local`,
  `rename_across_the_boundary_is_exdev`, `rename_within_local_only_names_is_local`,
  `folder_rename_carries_local_only_entries`, `rmdir_with_a_ds_store_is_enotempty`,
  `server_ds_store_is_readable_and_deletable_but_not_writable`,
  `server_entry_appearing_drops_the_local_one`, `read_only_mount_refuses_local_only_creates`,
  `local_only_content_is_gone_after_the_core_is_dropped`,
  `fuse_backend_uploads_ds_store_as_before` (empty list: an ordinary save).
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --test it local_only::`; expected FAIL.
- [ ] **Step 3: Implement** in `src/core/local_only.rs` (create, open, read, write, truncate,
  rename, remove of local-only inodes, and the "server entry wins" drop), with the hooks in the
  listed core files. Keep the existing "local entry" code paths (local folders, pending
  creates) unchanged; `Origin::LocalOnly` is checked before them.
- [ ] **Step 4: Run** the filter (PASS), then the whole `cargo test -p mindmount-mount --test it`
  (no FUSE behaviour changed: the default list is empty).
- [ ] **Step 5: Commit** `feat(mount): local-only names stay in the mount's own folder`.

---

### Task 5: The NFS backend, reading: lookups, attributes, listings, read sessions

**Files:**
- Create: `src/nfs/{mod,errors,attrs,listings,sessions,adapter}.rs`
- Modify: `src/lib.rs` (`#[cfg(unix)] pub mod nfs;`), `crates/mindmount-mount/Cargo.toml`
  (`[target.'cfg(unix)'.dependencies] mindmount-nfs = { path = "../mindmount-nfs" }`,
  `async-trait`)
- Test: `crates/mindmount-mount/tests/it/nfs_read.rs` (new; `mod nfs_read;` in `main.rs`)

**Interfaces:**
- Consumes: `MountCore` (`lookup`, `getattr`, `readlink`, `opendir`, `readdir`, `releasedir`,
  `open`, `read`, `release`, `attr_ttl`); Task 2's trait.
- Produces:
  - `pub struct NfsMount { core: MountCore, sessions: Arc<Sessions>, listings: Listings }` in
    `src/nfs/adapter.rs`, `impl NFSFileSystem for NfsMount`;
    `NfsMount::new(core: MountCore, save_idle: Duration) -> NfsMount`;
    `NfsMount::close_all_sessions(&self, deadline: Duration) -> ShutdownReport` (writes in
    Task 6; reads only release here).
  - `errors::nfsstat_of(errno: Errno) -> nfsstat3`: one table, tested; at least `ENOENT→NOENT`,
    `EEXIST→EXIST`, `ENOTDIR→NOTDIR`, `EISDIR→ISDIR`, `ENOTEMPTY→NOTEMPTY`, `EACCES→ACCES`,
    `EPERM→PERM`, `EROFS→ROFS`, `ENAMETOOLONG→NAMETOOLONG`, `EFBIG→FBIG`, `ENOSPC→NOSPC`,
    `ESTALE→STALE`, `EXDEV→XDEV`, `EINVAL→INVAL`, anything else `IO`.
  - `attrs::fattr_of(attr: &Attr) -> fattr3` (`nlink` ≥ 1: 2 for folders; `fileid = ino`;
    times from `mtime`, as `adapter.rs::file_attr` does for FUSE).
  - File ids: `fileid3 = Ino.0`. A file id with no inode, or an orphan without a live session,
    answers `NFS3ERR_STALE`.
  - `listings::Listings`: snapshots keyed by `(folder Ino, verifier: u64)`; a new verifier at
    cookie 0; cookie = the core's `DirItem::offset`; a snapshot dropped at its last page or
    after `save_idle`; an unknown verifier takes a fresh snapshot and continues at the cookie's
    offset. `.` and `..` stay as the core gives them.
  - `sessions::Sessions` read side: `read(ino, offset, count)` keeps one core read handle per
    file; before each `READ` it compares the handle's ETag with the core's cached record
    (`getattr` from cache, no request while fresh) and reopens on a change; a handle that reads
    a write buffer is not checked; closed after `save_idle` without `READ`.
  - Virtual files (`/.mindmount/status`, `errors`): rendered at `GETATTR`, `READ` serves that
    rendering, no session.

- [ ] **Step 1: Write the failing tests** in `tests/it/nfs_read.rs`, calling `NfsMount`'s
  trait methods directly (no kernel): `nfs_lookup_and_getattr_match_the_core`,
  `nfs_listing_larger_than_a_page_is_complete` (2,500 files, pages of 100: every name once),
  `nfs_two_listings_of_one_folder_do_not_mix`,
  `nfs_listing_resumes_after_its_snapshot_expired`,
  `nfs_listing_resumes_after_its_cookie_entry_was_deleted`,
  `nfs_read_session_returns_new_bytes_after_a_change_elsewhere` (read, change through the API,
  wait past freshness, read again: new bytes),
  `nfs_sequential_read_of_a_large_file_keeps_one_session` (the open request count stays 1),
  `nfs_status_file_size_matches_its_bytes`, `nfs_unknown_file_id_is_stale`,
  and a unit test of `nfsstat_of` over the table.
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --test it nfs_read::`; expected FAIL.
- [ ] **Step 3: Implement** the files above. Every trait method that reaches the core runs on
  the caller's tokio task (nfsserve already spawns one per request).
- [ ] **Step 4: Run** the filter (PASS) and `cargo clippy -p mindmount-mount --all-targets --
  -D warnings`.
- [ ] **Step 5: Commit** `feat(mount): the NFS backend serves lookups, listings and reads`.

---

### Task 6: The NFS backend, writing: write sessions, creates, renames, deletes

**Files:**
- Modify: `src/nfs/{adapter,sessions}.rs`
- Test: `crates/mindmount-mount/tests/it/nfs_write.rs` (new; `mod nfs_write;` in `main.rs`)

**Interfaces:**
- Consumes: `MountCore` (`create`, `open`, `write`, `setattr`, `flush`, `release`, `mkdir`,
  `unlink`, `rmdir`, `rename`, `send_queue_and_wait`), Task 5's `Sessions`.
- Produces:
  - Write sessions (spec §The adapter, "Write sessions"): states `Open`, `Closing`; one per
    file under a per-file async lock; opened write-only (`OpenMode { write: true, .. }`); idle
    timer from the finish of the last in-flight `WRITE`/`SETATTR(size)`; idle close =
    `flush` then `release`; a `WRITE` during `Closing` waits, then opens a new session.
    `fn should_save_now(&self) -> bool` on the session is the one place a future size limit
    goes (today: true only at idle close, rename, shutdown).
  - `CREATE`: `EXCLUSIVE` → core `create` with `exclusive`; `UNCHECKED`/`GUARDED` → core
    `lookup` first: missing → core `create`; existing file → `GUARDED` `NFS3ERR_EXIST`,
    `UNCHECKED` the file's write session (cut to 0 only when the request's size is `Some(0)`);
    existing folder → `NFS3ERR_EXIST`.
  - `RENAME`: if the target name is a silly-rename name
    (`fn is_silly_rename_name(name: &str) -> bool`: Linux `^\.nfs[0-9a-f]+$`, macOS
    `^\.nfs\.[0-9a-f]+\.[0-9a-f]+$`, unit-tested against real samples from the clients'
    sources), see below; otherwise close the source's session (save), close sessions below a
    renamed folder, run the core's `rename`, then release a replaced target's session without
    a save.
  - Silly rename: make sure the file has a write session (open write-only, saving nothing),
    keep its read session, mark both "held" (no idle close), run the core's `unlink` of the
    source, and map the `.nfs` name in that folder to the orphan's file id; `LOOKUP`/`GETATTR`
    of that name answer from the orphan; the client's `REMOVE` of it releases both sessions
    and answers `NFS3_OK`.
  - `REMOVE`: core `unlink` (or `rmdir` for a folder), then release the file's sessions with no
    save.
  - `SETATTR`: size only, through the file's write session; mode, owner and times accepted and
    ignored.
  - `SYMLINK` → `NFS3ERR_PERM`.
  - `close_all_sessions(deadline)`: every write session's `flush` + `release` within `deadline`,
    returning the core's `ShutdownReport` shape (saved, unsaved).

- [ ] **Step 1: Write the failing tests** in `tests/it/nfs_write.rs` (trait calls, no kernel;
  idle tests use a short `save_idle`, e.g. 50 ms, and the server's change list to count
  saves): `nfs_quiet_writer_is_saved_once_through_group_commit`,
  `nfs_write_during_an_idle_close_is_saved_too`, `nfs_save_happens_before_rename`,
  `nfs_rename_over_a_file_with_a_session_does_not_upload_the_target`,
  `nfs_rename_over_a_read_file_serves_the_new_content`,
  `nfs_remove_with_a_session_uploads_nothing`, `nfs_deleted_open_file_never_uploads`
  (rename to `.nfs0000000000000001000000a1`, more `WRITE`s, `READ` returns them, `REMOVE`;
  the server has neither name and no new version), `nfs_write_over_a_newer_save_is_refused`
  (open via `WRITE`, another client saves, idle close: an `ESTALE` line in the errors file, the
  server keeps the other save), `nfs_unchecked_create_of_an_existing_file_keeps_its_content`,
  `nfs_guarded_create_of_an_existing_name_is_exist`,
  `nfs_exclusive_create_of_a_lock_file_claims_it_at_once`,
  `nfs_read_after_write_returns_the_written_bytes`, `nfs_symlink_is_perm`,
  `nfs_close_all_sessions_saves_everything`, and unit tests of `is_silly_rename_name`.
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --test it nfs_write::`; expected FAIL.
- [ ] **Step 3: Implement** as above.
- [ ] **Step 4: Run** the filter, then the whole `cargo test -p mindmount-mount --test it`.
- [ ] **Step 5: Commit** `feat(mount): the NFS backend saves quiet files and handles renames and open deletes`.

---

### Task 7: The runner, mount options, the mount table and `--backend`

**Files:**
- Create: `src/nfs/{options,mount_table,runner}.rs`
- Modify: `crates/mindmount-cli/Cargo.toml` (`mindmount-mount` and `toml` under
  `[target.'cfg(unix)'.dependencies]`), `crates/mindmount-cli/src/{main,mount}.rs`
- Test: unit tests in the new files and in `crates/mindmount-cli/src/mount.rs`

**Interfaces:**
- Consumes: Task 6's `NfsMount`, `close_all_sessions`; Task 2's `handle_until`.
- Produces:
  - `options::mount_options(os: Os, port: u16, attr_ttl: Duration, read_only: bool) -> String`
    with `enum Os { Linux, MacOs }`; values from Global Constraints; `actimeo` is
    `attr_ttl` rounded up to whole seconds (at least 1). Doc comment states the `timeo` rule
    (spec §Mount options).
  - `mount_table::loopback_nfs_at(mountpoint: &Path) -> io::Result<AtMountPoint>` with
    `enum AtMountPoint { Nothing, LoopbackNfs { port: u16 }, Other { description: String } }`,
    reading `/proc/self/mountinfo` (Linux) or `getmntinfo(MNT_NOWAIT)` (macOS), never touching
    the mount point. The parsers are pure functions over text/records, unit-tested with
    samples.
  - `runner::run(mountpoint: &Path, config: MountConfig, client: Client) -> io::Result<()>`,
    `cfg(unix)`, following spec §The runner: start-up check (stale loopback NFS with a dead
    port → `umount -f` on macOS / `umount -l` on Linux; live → `already mounted`; other →
    refuse naming it); core with `NoopNotifier`; feed; bind `127.0.0.1:0`; run `/sbin/mount_nfs`
    (macOS) or `mount -t nfs` (Linux) with `127.0.0.1:/`; poll the mount table every 1 s;
    shutdown order unmount → `close_all_sessions(flush deadline)` → late pass → stop feed and
    server; macOS `EBUSY` logs `the mount is in use; close the programs using it, or press
    Ctrl-C again` and keeps serving; a second signal: macOS `umount -f` bounded to 5 s, then
    exit status 1 with the unsaved count. The ordering logic sits behind small traits so it is
    tested with fakes, as `runner.rs` (FUSE) does.
  - CLI: `MountArgs.backend: Backend` (`--backend fuse|nfs`, default
    `Backend::default_for_this_os()`); on macOS `fuse` exits 1 with the refusal text; on macOS
    the mount point must be owned by the user (`metadata().uid() == getuid()`) or exit 1 with
    `the mount point must be a folder you own: <path>`; on Linux `--backend nfs` checks root
    (`geteuid() == 0`) and `mount.nfs` on `PATH`/`/sbin`, else exit 1 naming what is missing;
    `--cache-dir` default per OS; `config.use_backend(backend)` before `config.apply`. The
    `mount` module and `Command::Mount` are `cfg(unix)`; the FUSE runner call stays
    `cfg(target_os = "linux")`. The command's help text no longer says "Linux, FUSE".

- [ ] **Step 1: Write failing tests:** `options_for_linux`, `options_for_macos`,
  `actimeo_rounds_up_and_is_at_least_one`, `read_only_adds_ro_or_rdonly`,
  `mountinfo_finds_a_loopback_nfs_mount_and_its_port`, `mountinfo_reports_other_mounts`,
  `mountinfo_with_nothing_mounted`, runner fakes: `a_signal_unmounts_then_saves_then_stops`,
  `an_external_umount_only_saves`, `a_busy_macos_unmount_keeps_serving`,
  `a_second_signal_forces_exit`, `a_stale_loopback_mount_is_cleared_at_start`,
  `a_live_loopback_mount_is_refused`, `another_mount_is_refused`; CLI:
  `backend_defaults_per_os`, `nfs_backend_uses_the_macos_names`,
  `macos_refuses_the_fuse_backend` (`cfg(target_os = "macos")`).
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --lib nfs::` and
  `cargo test -p mindmount-cli --bins`; expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both (PASS); `cargo clippy --all-targets -- -D warnings`; the CLI
  dependency check from `AGENTS.md` (it must still pass: `mindmount-nfs` adds none of the
  banned crates).
- [ ] **Step 5: Commit** `feat(cli): mindmount mount --backend nfs`.

---

### Task 8: The Linux e2e gate

**Files:**
- Modify: `Dockerfile` (new stage `mount-nfs`: `FROM mount`, plus `nfs-common`; the `mount`
  stage is unchanged), `docker/mount-e2e/docker-compose.yaml` (service `mount-nfs`),
  `docker/mount-e2e/runner.Dockerfile` (Node, npm and the benchmark's npm cache and lockfile),
  `docker/mount-e2e/run.sh` (build the new image), `docker/mount-e2e/tests/conftest.py`
  (`MOUNT_NFS = "/share/nfs/fs"`)
- Create: `docker/mount-e2e/nfs.toml` (the benchmark's `rejected_names`, copied with a comment
  pointing at `docker/mount-bench/mount.toml`), `docker/mount-e2e/tests/test_nfs.py`

**Interfaces:**
- Consumes: Task 7's CLI. The benchmark's fixtures (`docker/mount-bench/fixtures/npm/v1/`
  `package.json`, `package-lock.json`, prepared by `docker/mount-bench/fixtures/prepare.sh`);
  reuse them, do not add a new package set.
- Produces: `mount-nfs` sidecar: `command: ["--server", "http://mindmount:7070", "mount",
  "/share/nfs/fs", "--backend", "nfs", "--config", "/nfs.toml", "--uid", "1000", "--gid",
  "1000"]`, `cap_add: [SYS_ADMIN]`, `security_opt: [apparmor:unconfined]` (or `privileged:
  true` only if Task 1 recorded that it is needed, with that reason as a comment), the same
  share propagation as the FUSE sidecars, healthcheck `cat /share/nfs/fs/.mindmount/status`;
  the runner `depends_on` it.

- [ ] **Step 1: Write `test_nfs.py`** (each test in its own folder under the mount, as
  `test_behaviour.py` does with its `folder` fixture): `test_ls_cat_grep_find`,
  `test_create_edit_rename_delete`, `test_editor_style_save` (temp file, `fsync`,
  `os.replace`; the server has the new bytes after the idle time),
  `test_git_clone_status_commit` (clone a bare repository the test makes under `/tmp`; edit,
  `git add`, `git commit`; `git status` clean; the commit's files readable through the API),
  `test_npm_install_offline` (the benchmark's v1 lockfile, `npm ci --offline --no-audit
  --no-fund --ignore-scripts --no-bin-links --cache <runner cache>`; `node -e
  "require('<a package from the lockfile>')"` succeeds), `test_change_through_the_api_shows`
  (prints the measured delay; asserts only under 10 s), `test_local_only_names_stay_off_the_server`
  (`.DS_Store`, `._x`, `.Trashes/x` readable on the mount; `stat` through the API is 404),
  `test_deleted_open_file_never_reaches_the_server` (open, unlink, write, close; the server
  has no `.nfs*` entry), `test_slow_writer_versions` (`pv -L 512k` of 4 MiB into a file;
  prints the number of versions from the file's history; asserts only ≥ 1).
- [ ] **Step 2: Run** `docker/mount-e2e/run.sh -k test_nfs` in the background; wait for its
  notice. Expected first: the sidecar's healthcheck passes, then tests pass. Fix what fails
  in Tasks 4–7's code, with a core test for each bug found.
- [ ] **Step 3: Record** the printed delay and versions per file for the PR description and
  the Mac page (Task 10).
- [ ] **Step 4: Commit** `test(e2e): the NFS backend's workloads in Docker`.

---

### Task 9: The macOS smoke job

**Files:**
- Create: `.github/workflows/macos-smoke.yml`, `.github/scripts/macos-smoke.sh`

**Interfaces:**
- Produces: job `macos-smoke` on `macos-latest`; triggers `push` to `main`,
  `workflow_dispatch`, and `pull_request` with `paths`: `crates/mindmount-nfs/**`,
  `crates/mindmount-mount/**`, `crates/mindmount-cli/**`, `crates/mindmount-client/**`,
  `crates/mindmount-proto/**`, `crates/*/Cargo.toml`, `Cargo.toml`, `Cargo.lock`,
  `.github/workflows/macos-smoke.yml`, `.github/scripts/macos-smoke.sh`. `timeout-minutes`
  set (the privacy approval can hang forever).

- [ ] **Step 1: Write the script.** It builds `mindmount` and `mindmount-server` (`cargo build
  --locked -p mindmount-cli -p mindmount-server`); `brew install postgresql@17`, starts it,
  creates the database; downloads `rustfs-macos-aarch64-v1.0.4.zip` and checks it against the
  release's `SHA256SUMS` (fail on mismatch), starts it with a bucket folder; runs
  `mindmount-server migrate` and `serve` in open mode (the e2e compose file's environment is
  the reference); `mkdir ~/mnt`; starts `mindmount mount ~/mnt --backend nfs` in the
  background as the runner user; waits for `~/mnt/.mindmount/status`. If the mount command
  fails at `mount_nfs`, print `::warning::macOS could not mount NFS: <error>` and exit 0.
  Otherwise: write a file, read it back, `git init`, `add`, `commit`, `git status` clean,
  write `.DS_Store` and check the API has no such file, `kill -INT` the mount, wait for it to
  exit 0, check `~/mnt` is no longer in `mount` output. Any failure there exits 1.
- [ ] **Step 2: Lint** the script with `bash -n` and `shellcheck` if present; check the
  workflow with `actionlint` if present. It runs on GitHub only; do not run it on this box.
- [ ] **Step 3: Commit** `ci: a macOS smoke test of the NFS mount`.

---

### Task 10: Docs and glossary

**Files:**
- Create: `docs/guide/macos.md`
- Modify: `docs/guide/mount.md`, `docs/guide/README.md` (index), `README.md`,
  `docs/specs/2026-10-24-mindmount-mount-design.md`, `docs/glossary.md`, `AGENTS.md`

- [ ] **Step 1: `docs/guide/macos.md`**: build from source, `mindmount mount ~/work/fs`, stop
  with Ctrl-C or `umount`, and every item of spec §What differs on NFS with the measured
  numbers from Tasks 1 and 8 (freshness, versions per file for a slow writer, time to `EIO`),
  the privacy approval (Full Disk Access if the first `ls` hangs), `.DS_Store` and `._*`,
  `.nfs<hex>` names, npm's flags and `rejected_names`, Unicode names.
- [ ] **Step 2: `docs/guide/mount.md`**: `--backend`, `local_only_names`, `nfs_save_idle_ms`,
  the macOS cache folder; "Linux only" sentences changed. `README.md`: macOS where Linux is
  named. Guide index: the new page.
- [ ] **Step 3: Mount spec**: "Non-goals" no longer says the mount is Linux only; a short
  "NFS backend" section pointing at `docs/specs/2026-11-19-macos-mount.md`.
- [ ] **Step 4: Glossary**: add **Backend**, **Local-only name**, **Write session**, **Read
  session**; change **Mount** (Linux through FUSE, macOS through NFS), **Save** and **Dirty
  file** (on `nfs` a save happens after the idle time, not at `close`).
- [ ] **Step 5: `AGENTS.md`**: the crate table gets `mindmount-nfs`; the `mindmount-mount` row
  mentions the NFS backend; the commands list names the macOS smoke workflow.
- [ ] **Step 6: Check** no tracked file names the internal product notes folder, no item codes,
  no email addresses: `git grep -n -e 'docs/product' -- docs README.md AGENTS.md` prints
  nothing.
- [ ] **Step 7: Commit** `docs: the macOS mount`.

---

### Task 11: Whole-branch verification

- [ ] **Step 1:** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; the
  CLI dependency check from `AGENTS.md`. All clean.
- [ ] **Step 2:** `cargo test --workspace` in the background; wait for the notice. All pass.
- [ ] **Step 3:** `docker/mount-e2e/run.sh` (the whole suite, FUSE and NFS) in the background;
  wait. All pass; `known-pjdfstest-failures.txt` unchanged (NFS does not run pjdfstest).
- [ ] **Step 4:** `git log --oneline origin/main..` shows the verbatim vendoring commit first
  among the crate's commits; `git diff <verbatim commit> -- crates/mindmount-nfs` is our whole
  change set.
- [ ] **Step 5:** Report the numbers (freshness, versions per file, time to `EIO`) and the
  decisions made during the build to the team lead for the PR.
