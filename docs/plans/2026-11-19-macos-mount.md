# macOS Mount Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `mindmount mount <dir> --backend nfs` serves the mount through an NFSv3 server inside
the process on `127.0.0.1`, mounted with the system's NFS client: the default on macOS, a
tested option on Linux.

**Architecture:** The `nfsserve` crate is vendored as `crates/mindmount-nfs` and owned by us.
A new backend in `crates/mindmount-mount/src/nfs/` implements its `NFSFileSystem` trait over
the existing `MountCore`, making up the open handles NFS lacks (write and read sessions) and
paging listings from snapshots. The core gains local-only names. A runner binds the server,
runs `mount_nfs` / `mount -t nfs`, and shuts down in the FUSE runner's order through the
core's own `shutdown`. The work starts with a proof that decides whether it goes on.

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
  and commit, and the one change to the verbatim copy (the `authors` line, which holds email
  addresses, is left out).
- Defaults (spec §Settings, §Mount options): `nfs_save_idle_ms = 1000` (above 0);
  `local_only_names` on `nfs` = `[".DS_Store", "._*", ".Spotlight-V100", ".Trashes",
  ".fseventsd", ".TemporaryItems", ".apdisk", ".VolumeIcon.icns"]`, on `fuse` = `[]`; NFS
  options `vers=3,tcp,port=P,mountport=P,soft,timeo=600,retrans=2,actimeo=<ceil(attr_ttl s)>,
  rsize=1048576,wsize=1048576`, plus `locallocks` (macOS) or `nolock,noacl` (Linux), plus
  `rdonly` (macOS) or `ro` (Linux) with `--read-only`. Export path and mount source:
  `127.0.0.1:/mindmount-<port>`.
- `--backend` defaults: `fuse` on Linux, `nfs` on macOS. macOS refusal text: `the FUSE backend
  is Linux only; macOS uses --backend nfs`. `--cache-dir` default on macOS:
  `~/Library/Caches/mindmount` (from `HOME` at run time).
- No size limit on saves (a "Needs your call" item). Idle close, rename and shutdown reach the
  core through one save path in the sessions code; its doc comment says a size limit would be
  one check there. No placeholder method for it.
- macOS-only code is thin: wrappers over pure functions that take an `Os` value and are
  unit-tested on Linux. The first macOS compile is the `macos-smoke` run on the PR.
- No compat code, no aliases, no fallbacks for old behaviour. No item codes, no time estimates,
  no email addresses, no credentials in code or logs. Files this branch adds or changes never
  mention the internal product notes folder.
- New internal terms (backend, local-only name, write session, read session) go into
  `docs/glossary.md` (Task 10); use them in code comments from the start.
- Box: 2 vCPUs. One `cargo build`/`cargo test`/`docker build` at a time across all agents. Run
  long commands in the background and wait for the completion notice (or `kill -0 <pid>`);
  never `until ! pgrep -f` loops. Docker: throwaway containers (`--rm`) and compose projects,
  `down -v` by project, never a global prune; `paperclip-*` containers are not ours; do not
  touch `.worktrees/speed-measure`.
- Tests: focused filters while building; several filters go after `--`
  (`cargo test -p X --lib -- a:: b::`), cargo takes only one before it. Once per task the whole
  `it` binary of each crate changed; `cargo test --workspace` and `docker/mount-e2e/run.sh` once
  in Task 11. Prefer the core's hold seams (`hold_requests`, `hold_answers`) over sleeps in
  timing tests; the box is small and sleeps flake.
- Commits: `type(scope): what changed`, staged by explicit path (with `Cargo.lock` whenever a
  dependency changes), ending with the `Co-Authored-By` line Claude Code provides. Never
  `git add -A`, never a bare `git stash`. Never push unless the team lead says so.

## Review Focus

1. **A write to a file another mount changed after this Mac read it.** The partial `WRITE`
   must be refused (`ESTALE` into `/.mindmount/errors`), never overwrite the newer save. Task
   6's `nfs_write_over_a_newer_save_is_refused` pins it (write sessions open write-only).
2. **An editor save while the old file is still being read.** `write tmp; rename tmp target`
   while a read session on `target` is open must leave the new content on the server, and the
   next `READ` of `target`'s new file id must return it; the old id answers `NFS3ERR_STALE`.
   Task 6's `nfs_rename_over_a_read_file_serves_the_new_content` pins it.
3. **`git` creating `index.lock` exclusively, writing it and renaming it, inside one idle
   time.** The save must happen before the rename, and the server must hold `index` with the
   content and no `index.lock`. Task 6's `nfs_save_happens_before_rename` pins it; the e2e
   `git commit` checks it end to end.
4. **A temp file deleted while open and still written** (`tmpfile()`, SQLite journals). Nothing
   may reach the server. Task 6's `nfs_deleted_open_file_never_uploads` pins it.
5. **A large folder listed through replies the handler cuts short.** Every name once when
   nothing changes; a listing finishes when its snapshot expired. Task 2's
   `readdir_pages_by_entry_cookie_until_end`, Task 5's
   `nfs_listing_survives_short_replies` and `nfs_listing_resumes_after_its_snapshot_expired`,
   and the e2e's 3,000-file folder pin it.

---

## File map

| Area | Files |
|---|---|
| Vendored server | `crates/mindmount-nfs/` (new: `Cargo.toml`, `LICENSE`, `VENDORED.md`, `src/**`) |
| Settings | `crates/mindmount-mount/src/config.rs`, `src/names.rs` |
| Local-only names | `crates/mindmount-mount/src/inodes.rs`, `src/core/local_only.rs` (new), `src/core/{mod,lookup,dir,namespace,read}.rs`, `src/core/write/{open,mod,release}.rs`, where a feed line or listing drops a folder's inodes |
| Shared runner parts | `src/shutdown_order.rs` (new, `pub(crate)`: `ShutdownCore`, moved out of the Linux-only `runner.rs`); `src/config.rs` (`process_owner`, moved likewise) |
| NFS backend | `crates/mindmount-mount/src/nfs/{mod,errors,attrs,listings,sessions,adapter,options,mount_table,runner}.rs` (new), `src/lib.rs`, `Cargo.toml` |
| CLI | `crates/mindmount-cli/{Cargo.toml,src/main.rs,src/mount.rs}` |
| Core tests | `crates/mindmount-mount/tests/it/{local_only,nfs_read,nfs_write}.rs` (new), `tests/it/main.rs`, `tests/common/mod.rs` |
| E2e | `Dockerfile` (new `mount-nfs` stage), `docker/mount-e2e/{docker-compose.yaml,runner.Dockerfile,run.sh,nfs.toml}`, `docker/mount-e2e/tests/{conftest,test_nfs}.py`, `docker/mount/cleanup-share.sh`, `.github/workflows/ci.yml` (`modprobe nfs` in `mount-e2e`) |
| macOS CI | `.github/workflows/macos-smoke.yml` (new), `.github/scripts/macos-smoke.sh` (new) |
| Docs | `docs/guide/{macos,mount,README}.md`, `docs/specs/2026-10-24-mindmount-mount-design.md`, `docs/specs/2026-11-19-macos-mount.md` (Evidence), `docs/glossary.md`, `README.md`, `AGENTS.md` |

`src/` alone below means `crates/mindmount-mount/src/`.

---

### Task 1: The proof (owner decision 8) — a failure stops the work

**Files:**
- Create: `crates/mindmount-nfs/` (the verbatim copy)
- Modify: root `Cargo.toml` (`exclude`), `docs/specs/2026-11-19-macos-mount.md` (§Evidence)
- Scratch only, never committed: the proof's Dockerfile and scripts, in the session scratchpad

**Interfaces:**
- Produces: `crates/mindmount-nfs/` holding upstream verbatim (package still `nfsserve`; Task 2
  renames it), with `examples/mirrorfs.rs`.

- [ ] **Step 1: Vendor upstream verbatim.** Take `huggingface/nfsserve` at the commit `main`
  points to (`327b4553`, whose code equals the 0.11.0 release). Copy its whole tree except
  `.github/` (`src/`, `examples/` with both `demo.rs` and `mirrorfs.rs`, `Cargo.toml`,
  `Cargo.lock`, `LICENSE`, `README.md`) into `crates/mindmount-nfs/`, with one exception: the
  `authors` line of `Cargo.toml` is left out, because it holds email addresses and this repo
  holds none (`LICENSE` keeps its copyright lines). Add `VENDORED.md`: the repository URL, the
  full commit hash, and the line "`authors` removed from `Cargo.toml`", nothing else. Add `exclude = ["crates/mindmount-nfs"]`
  to the root `[workspace]`: as a member, upstream's formatting and warnings would fail
  `cargo fmt --all --check` and `clippy -D warnings`; Task 2 removes the line. Check `LICENSE`
  byte for byte against upstream.

- [ ] **Step 2: Commit the verbatim copy.**

```bash
git add Cargo.toml crates/mindmount-nfs
git commit -m "chore(nfs): vendor nfsserve verbatim from huggingface/nfsserve"
```

- [ ] **Step 3: Build the proof image (scratch).** Debian trixie with `rust:1.99.1`,
  `nfs-common`, `git`, `nodejs`, `npm`, `python3`, `procps`; it builds
  `cargo build --release --example mirrorfs --features demo` from a copy of
  `crates/mindmount-nfs/`. Run the build in the background; nothing else builds meanwhile.

- [ ] **Step 4: Mount in the proof container.** `docker run --rm --cap-add SYS_ADMIN
  --security-opt apparmor:unconfined` (the FUSE sidecars' set). Inside: make `/srv/tree` with a
  few files and a folder of 3,000 files; start `mirrorfs /srv/tree` (it listens on a fixed
  port, 11111 upstream; record it); then
  `mount -t nfs -o vers=3,tcp,port=11111,mountport=11111,nolock,noacl,soft,timeo=600,retrans=2,actimeo=1,rsize=1048576,wsize=1048576 127.0.0.1:/ /mnt/proof`.
  If it fails with `EPERM`, retry once with `--privileged` and record that the e2e sidecar
  needs it and why. If it fails because the `nfs` module is not loaded and the kernel does not
  load it on demand, pause and ask the team lead before loading a module on the host.

- [ ] **Step 5: Run the workloads** in `/mnt/proof`, each with exit code and time recorded:
  1. `ls -a` of the 3,000-file folder: 3,000 names plus `.` and `..`, `ls -a | sort | uniq -d`
     prints nothing. If it fails only by duplicates or a loop, it is the known upstream
     `READDIR` paging bug: patch the `READDIR` handler to pass the client's cookie to
     `readdir`, as `READDIRPLUS` does (uncommitted for now), rebuild, rerun. That is not a
     proof failure.
  2. `git clone https://github.com/git/git-scm.com` (or another public repository of a few
     thousand files), `git status` (clean), edit a file, `git add`, `git commit`, `git status`
     (clean), `git fsck`.
  3. Editor-style save: write `notes.md`; write `.notes.md.tmp`, `fsync`, `os.replace` it over
     `notes.md` (a short Python script); read back and compare; `/srv/tree/notes.md` has the new
     bytes.
  4. `npm init -y && npm install express typescript` from the registry; `node -e
     "require('express')"` succeeds; `npx tsc --version` prints a version.
  5. Kill `mirrorfs` with the mount in place; time `stat /mnt/proof` until it fails; record the
     error and the seconds; `umount -l /mnt/proof`.

- [ ] **Step 6: The macOS check, from sources.** From Apple's open-source `mount_nfs`
  (`mount_nfs.c`, `mount_nfs.8`), the NFS client (`kext/nfs_vfsops.c`) and XNU
  (`bsd/vfs/vfs_syscalls.c`: `prepare_coveredvp`, `safedounmount`), write down whether a
  non-root user can mount `127.0.0.1:/…` onto a folder they own, whether `resvport`,
  `noresvport` or `sudo` matter, and who may unmount, citing file and function.

- [ ] **Step 7 (only if the team lead allows pushing a proof branch): one hosted macOS run.** A
  manual-dispatch workflow on a pushed proof branch builds `mirrorfs` on `macos-latest`, runs
  it as the runner user, `mount_nfs -o locallocks,vers=3,tcp,port=11111,mountport=11111,soft,timeo=600,retrans=2 127.0.0.1:/ ~/mnt`,
  then `ls`, write, read; kills `mirrorfs` and times `stat ~/mnt` until it fails. Record the run
  URL and results; delete the branch and workflow afterwards. Without the go-ahead, skip it: the
  source check stands and the first `macos-smoke` run confirms it.

- [ ] **Step 8: Judge.** The proof passes when Step 4 mounts (with `SYS_ADMIN`, or
  `privileged` recorded), workloads (1)–(4) exit 0 with their checks, and Step 6 finds non-root
  mounting possible. Step 5 (5) is a measurement. **If any criterion fails: stop, commit
  nothing more, report the evidence to the team lead.**

- [ ] **Step 9: Record and commit** (only after Step 8 passed). Add a "Proof (date)" list to
  spec §Evidence: the mount command and privilege used, each workload's result and time, the
  time to `EIO` (Linux, and macOS if Step 7 ran), the source check with citations, and, if
  Step 5 (1) needed it, that the `READDIR` patch is the one change made before Task 2. Correct
  the spec's "about 6 minutes" lines if the measurement differs.

```bash
git add docs/specs/2026-11-19-macos-mount.md crates/mindmount-nfs/src/nfs_handlers.rs  # the handler only if patched
git commit -m "docs(spec): the NFS proof's results"
```

---

### Task 2: The vendored crate is ours: `mindmount-nfs`

**Files:**
- Modify: root `Cargo.toml` (drop the `exclude`; `async-trait` into `[workspace.dependencies]`),
  `Cargo.lock`, `crates/mindmount-nfs/Cargo.toml`, `crates/mindmount-nfs/src/**`
- Delete: `crates/mindmount-nfs/{examples,Cargo.lock,README.md}`, the `demo` and `strict`
  features and their optional dependencies, code reachable only from them, and the
  Windows-only `"auto"` 127.88.x.y bind
- Test: unit tests inside `crates/mindmount-nfs/src/` (`#[cfg(test)]` modules)

**Interfaces:**
- Produces (used by Tasks 5–7):
  - package and lib `mindmount-nfs` / `mindmount_nfs`; `[lints] workspace = true`;
    `edition.workspace`, `rust-version.workspace`, `publish.workspace`; workspace versions of
    `tokio`, `tracing`, `anyhow`, `async-trait`.
  - The `NFSFileSystem` trait as upstream, except:
    - listings: `async fn readdir(&self, dirid: fileid3, cookie: u64, verifier: cookieverf3,
      max_entries: usize) -> Result<ReadDirResult, nfsstat3>`;
      `ReadDirResult { entries: Vec<DirEntry>, end: bool, verifier: cookieverf3 }`;
      `DirEntry { fileid: fileid3, name: filename3, attr: fattr3, cookie: u64 }`.
      `readdir_simple`, `DirEntrySimple`, `ReadDirSimpleResult` are deleted. `READDIR` and
      `READDIRPLUS` both call `readdir`, send each entry's own `cookie` and the result's
      `verifier`, and never check the verifier themselves (the file system does). A reply cut
      short by `count`/`maxcount` sends `eof = false`, as today.
    - creates: `async fn create(&self, dirid: fileid3, filename: &filename3, how: CreateHow)
      -> Result<(fileid3, fattr3), nfsstat3>` with `pub enum CreateHow { Unchecked(sattr3),
      Guarded(sattr3), Exclusive }`. `create_exclusive` is deleted, and so is the handler's
      own `GUARDED` lookup: the file system decides.
  - `LINK` and `MKNOD` answer `NFS3ERR_PERM` with empty post-op attributes, not
    `PROC_UNAVAIL`.
  - `NFSTcpListener::handle_until(self, stop: impl Future<Output = ()> + Send) -> io::Result<()>`
    accepts until `stop` completes, then returns; `handle_forever` is deleted.
    `with_export_name` stays (the runner exports `/mindmount-<port>`).

- [ ] **Step 1: Write the failing tests** in the crate, with a fake `NFSFileSystem` of 2,500
  entries driven through the real `READDIR`/`READDIRPLUS` handlers with small `count` and
  `maxcount`: `readdir_pages_by_entry_cookie_until_end` (every name once, in order, `eof` only
  on the last reply), `readdirplus_sends_the_file_systems_verifier`,
  `create_passes_the_mode_to_the_file_system` (UNCHECKED, GUARDED, EXCLUSIVE each arrive as
  the matching `CreateHow`), `link_and_mknod_answer_perm`, `listener_stops_when_asked`.
- [ ] **Step 2: Run** `cargo test -p mindmount-nfs`; expected: compile errors or FAIL.
- [ ] **Step 3: Implement** the trait changes, handlers, listener stop, rename and deletions.
  Fix every workspace lint (`cargo clippy -p mindmount-nfs --all-targets -- -D warnings`):
  `try_from` instead of `as`; a targeted `#[allow(clippy::cast_possible_truncation)]` with a
  one-line reason only where the value is provably in range. No crate-wide `allow`. Edition
  2024 fixes as the compiler asks.
- [ ] **Step 4: Run** `cargo test -p mindmount-nfs` (PASS); its clippy (clean);
  `cargo fmt --all --check`; the CLI dependency check from `AGENTS.md`.
- [ ] **Step 5: Commit.** `git diff <verbatim commit> -- crates/mindmount-nfs` is now our whole
  change set.

```bash
git add Cargo.toml Cargo.lock crates/mindmount-nfs
git commit -m "refactor(nfs): own the vendored server: workspace lints, listing cookies, create modes, stop"
```

---

### Task 3: Settings: backend, local-only names, idle time

**Files:**
- Modify: `src/config.rs`, `src/names.rs`, `src/lib.rs`, `src/core/write/mod.rs` (the one
  `check_new_name` caller)
- Test: unit tests in `src/config.rs` and `src/names.rs`

**Interfaces:**
- Produces:
  - `pub enum Backend { Fuse, Nfs }` in `src/config.rs` (re-exported), with
    `Backend::default_for(os: Os) -> Backend` and `pub enum Os { Linux, MacOs }` with
    `Os::current()`.
  - `pub const DEFAULT_NFS_SAVE_IDLE: Duration = Duration::from_millis(1000);`
  - `pub const DEFAULT_LOCAL_ONLY_NAMES_NFS: &[&str]` (the eight globs) in `src/names.rs`.
  - `MountConfig` gains `pub backend: Backend`, `pub local_only_names: NamePatterns`,
    `pub nfs_save_idle: Duration`. `MountConfig::new(root, cache_dir, owner)` keeps its
    signature (`Fuse`, empty list, default idle). `pub fn use_backend(&mut self, backend:
    Backend)` sets the backend and its `local_only_names` default; the CLI calls it before
    `apply`.
  - `MountSettings` gains `local_only_names: Option<Vec<String>>` and
    `nfs_save_idle_ms: Option<u64>` (0 refused: `nfs_save_idle_ms must be greater than 0`).
    `ConfigError::RejectedNames` becomes `ConfigError::NamePattern` (both lists).
  - `pub fn check_new_name(rejected: &NamePatterns, local_only: &NamePatterns, root: &FsPath,
    parent: &FsPath, name: &str) -> NameCheck` with `NameCheck::LocalOnly` when `name` or a
    folder segment below the root matches `local_only` and `rejected` does not.

- [ ] **Step 1: Write failing tests:** `use_backend_nfs_sets_the_macos_names`,
  `use_backend_fuse_keeps_local_only_empty`, `settings_override_local_only_names`,
  `zero_nfs_save_idle_is_refused`, `backend_defaults_per_os`,
  `local_only_names_match_below_a_matching_folder` (`.Trashes/a/b` + `x` → `LocalOnly`),
  `rejected_wins_over_local_only`, `status_folder_stays_reserved_with_local_only_names`.
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --lib -- config:: names::`; expected FAIL.
- [ ] **Step 3: Implement**; the core treats `LocalOnly` as `Allowed` until Task 4.
- [ ] **Step 4: Run** the unit tests (PASS) and `cargo test -p mindmount-mount --test it`
  (no change).
- [ ] **Step 5: Commit** `feat(mount): backend, local-only names and NFS idle settings`.

---

### Task 4: Local-only names in the core

**Files:**
- Create: `src/core/local_only.rs`
- Modify: `src/inodes.rs`, `src/core/{mod,lookup,dir,namespace,read}.rs`,
  `src/core/write/{open,mod,release}.rs`, the code that drops a folder's inodes on a feed line
  or a fresh listing
- Test: `crates/mindmount-mount/tests/it/local_only.rs` (new; `mod local_only;` in
  `tests/it/main.rs`); `tests/common/mod.rs` gains a builder for a core with
  `use_backend(Backend::Nfs)`

**Interfaces:**
- Consumes: Task 3's `NameCheck::LocalOnly`, `MountConfig::local_only_names`.
- Produces:
  - `Origin::LocalOnly`; `Handle::LocalOnly { ino: Ino, file: Arc<std::fs::File> }` with an arm
    in every `match` on `Handle`.
  - A local-only file's content is `<work dir>/local/<ino>` (the folder made in
    `MountCore::new`); a local-only folder has no file on disk.
  - The behaviour of spec §Local-only names, built in the five steps below.

Each step below writes its tests first in `tests/it/local_only.rs`, runs
`cargo test -p mindmount-mount --test it local_only::` to see them fail, implements, runs them
to see them pass. Where a test says "no request", it checks `RequestCounts`.

- [ ] **Step 1: Create, list, look up.** Tests:
  `ds_store_is_created_and_listed_without_a_request`, `trashes_folder_and_its_children_are_local`
  (`mkdir .Trashes`, create `.Trashes/x`), `lookup_finds_a_local_only_entry_without_a_request`.
  Implement `Origin::LocalOnly`, `create`/`mkdir` of a `LocalOnly` name, the listing merge and
  the lookup.
- [ ] **Step 2: The handle.** Tests: `ds_store_reads_back_what_was_written`,
  `appledouble_file_is_never_uploaded` (write `._a`, flush, release, `send_queue_and_wait`; the
  server has no `._a`), `truncate_of_a_local_only_file_is_local`. Implement
  `Handle::LocalOnly`: `read`, `write`, `setattr(size)`, `flush`, `fsync`, `release` on the
  file, saving nothing.
- [ ] **Step 3: Names change.** Tests: `rename_within_local_only_names_is_local`,
  `rename_across_the_boundary_is_exdev` (both directions),
  `folder_rename_carries_local_only_entries`, `unlink_of_a_local_only_file_is_local`,
  `rmdir_with_a_ds_store_is_enotempty`. Implement.
- [ ] **Step 4: Server entries with local-only names.** Tests:
  `server_ds_store_is_readable_and_deletable_but_not_writable` (open for writing, truncate and
  rename into or out of it `EPERM`; `unlink` deletes it on the server),
  `server_entry_appearing_drops_the_local_one`,
  `folder_removed_elsewhere_drops_its_local_only_entries`. Implement.
- [ ] **Step 5: Limits.** Tests: `read_only_mount_refuses_local_only_creates` (`EROFS`),
  `status_folder_stays_read_only_for_local_only_names`,
  `local_only_content_is_gone_after_the_core_is_dropped`,
  `fuse_backend_uploads_ds_store_as_before`. Implement.
- [ ] **Step 6: Run** the whole `cargo test -p mindmount-mount --test it` (no FUSE behaviour
  changed: the default list is empty).
- [ ] **Step 7: Commit** `feat(mount): local-only names stay in the mount's own folder`.

---

### Task 5: The NFS backend, reading: lookups, attributes, listings, read sessions

**Files:**
- Create: `src/nfs/{mod,errors,attrs,listings,sessions,adapter}.rs`, `src/shutdown_order.rs`
- Modify: `src/lib.rs` (`#[cfg(unix)] pub mod nfs;`, `pub(crate) mod shutdown_order;`), `src/runner.rs`
  (uses `shutdown_order`), `crates/mindmount-mount/Cargo.toml`
  (`[target.'cfg(unix)'.dependencies] mindmount-nfs = { path = "../mindmount-nfs" }`,
  `async-trait.workspace = true`), `Cargo.lock`
- Test: `crates/mindmount-mount/tests/it/nfs_read.rs` (new; `mod nfs_read;` in `main.rs`)

**Interfaces:**
- Consumes: `MountCore` (`lookup`, `getattr`, `readlink`, `opendir`, `readdir`, `releasedir`,
  `open`, `read`, `release`, `attr_ttl`, `shutdown`); Task 2's trait.
- Produces:
  - `src/shutdown_order.rs` (`pub(crate)`, so the `async fn` trait raises no public-trait
    lint): `ShutdownCore`, moved from `runner.rs` unchanged; `process_owner()` moves to
    `src/config.rs` (`cfg(unix)`, still `pub`, the CLI calls it). The FUSE and NFS runners
    share both.
  - `mindmount_mount::nfs` re-exports `mindmount_nfs` (`pub use mindmount_nfs as server;`) so
    the integration tests reach the trait and types.
  - `#[derive(Clone)] pub struct NfsMount` (every field an `Arc` or cheap clone: the core, the
    sessions, the listings) in `src/nfs/adapter.rs`, `impl NFSFileSystem for NfsMount`;
    `NfsMount::new(core: MountCore, save_idle: Duration) -> NfsMount`. The runner keeps a
    clone after giving one to the listener. The write methods answer `NFS3ERR_NOTSUPP` until
    Task 6, so this commit builds.
  - `errors::nfsstat_of(errno: Errno) -> nfsstat3`: one table, tested: `ENOENT→NOENT`,
    `EEXIST→EXIST`, `ENOTDIR→NOTDIR`, `EISDIR→ISDIR`, `ENOTEMPTY→NOTEMPTY`, `EACCES→ACCES`,
    `EPERM→PERM`, `EROFS→ROFS`, `ENAMETOOLONG→NAMETOOLONG`, `EFBIG→FBIG`, `ENOSPC→NOSPC`,
    `ESTALE→STALE`, `EXDEV→XDEV`, `EINVAL→INVAL`, `EOPNOTSUPP→NOTSUPP`, anything else `IO`.
  - `attrs::fattr_of(attr: &Attr) -> fattr3` (`nlink` 2 for folders, 1 otherwise; `fileid =
    ino`; times from `mtime`, as FUSE's `file_attr`).
  - `capabilities()` answers `ReadOnly` with `--read-only`, so `ACCESS` masks write bits.
  - File ids: `fileid3 = Ino.0`. A file id with no inode, or an orphaned inode, answers
    `NFS3ERR_STALE`, except an orphan held by a silly rename (Task 6).
  - `listings::Listings`: snapshots keyed by `(folder Ino, verifier)`, the verifier a
    `u64` counter carried as `cookieverf3` (`u64::to_be_bytes` / `from_be_bytes`); a new
    verifier at cookie 0; cookie = the core's `DirItem::offset`; a snapshot is dropped when a
    call asks at or past its end, or after `save_idle` unused; a call with an unknown verifier
    takes a fresh snapshot and continues at the cookie's offset. `.` and `..` stay as the core
    gives them.
  - `sessions::Sessions`, read side: one core read handle per file; before each `READ` the
    handle's ETag is compared with the core's cached record (no request while fresh) and the
    handle reopened on a change; a handle that reads a write buffer is not checked; closed
    after `save_idle` without a `READ`. `Sessions::read_count()` (a `test-seams` counter of
    read handles opened) for tests.
  - Virtual files (`/.mindmount/status`, `errors`): rendered at `GETATTR`, served by `READ`,
    no session.

- [ ] **Step 1: Write the failing tests** in `tests/it/nfs_read.rs`, calling `NfsMount`'s trait
  methods directly: `nfs_lookup_and_getattr_match_the_core`,
  `nfs_listing_larger_than_a_page_is_complete` (2,500 files, `max_entries` 100),
  `nfs_listing_survives_short_replies` (the same folder, but each call keeps only the first 7
  entries of what it got and asks again from the last kept cookie, as a cut reply makes the
  client do: every name once),
  `nfs_two_listings_of_one_folder_do_not_mix`,
  `nfs_listing_resumes_after_its_snapshot_expired`,
  `nfs_listing_resumes_after_its_cookie_entry_was_deleted`,
  `nfs_read_session_returns_new_bytes_after_a_change_elsewhere`,
  `nfs_sequential_read_of_a_large_file_keeps_one_session` (`read_count() == 1` over many
  `READ`s), `nfs_status_file_size_matches_its_bytes`, `nfs_unknown_file_id_is_stale`,
  `nfs_removed_file_id_is_stale`, `nfs_read_only_mount_reports_read_only_capabilities`, and a
  unit test of `nfsstat_of`.
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --test it nfs_read::`; expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the filter (PASS), `cargo test -p mindmount-mount --lib` (the FUSE
  runner's tests still pass after the move) and `cargo clippy -p mindmount-mount --all-targets
  -- -D warnings`.
- [ ] **Step 5: Commit** `feat(mount): the NFS backend serves lookups, listings and reads`.

---

### Task 6: The NFS backend, writing: write sessions, creates, renames, deletes

**Files:**
- Modify: `src/nfs/{adapter,sessions}.rs`
- Test: `crates/mindmount-mount/tests/it/nfs_write.rs` (new; `mod nfs_write;` in `main.rs`)

**Interfaces:**
- Consumes: `MountCore` (`create`, `open`, `write`, `setattr`, `flush`, `release`, `mkdir`,
  `unlink`, `rmdir`, `rename`, `shutdown`), Task 5's `Sessions`.
- Produces:
  - Write sessions (spec §The adapter): states `Open`, `Closing`; one per file under a per-file
    async lock; opened write-only (`OpenMode { write: true, .. }`). Opening one releases the
    file's read session; the next `READ` opens a read session while the write state exists,
    which the core serves from the buffer. The idle timer counts from the finish of the last
    in-flight `WRITE`/`SETATTR(size)`. Idle close: `flush` then `release`. A `WRITE` during
    `Closing` waits for it, then opens a new session. Idle close, rename and shutdown save
    through one function in `sessions.rs`; its doc comment states the save rule and says a
    size limit would be one check there.
  - `CREATE` by `CreateHow`: `Exclusive` → core `create` with `exclusive`, an existing name
    `NFS3ERR_EXIST`; `Unchecked`/`Guarded` → core `lookup` first: missing → core `create`;
    existing file → `Guarded` `NFS3ERR_EXIST`, `Unchecked` the file's write session, cut to 0
    only when the `sattr3` size is `Some(0)`; existing folder → `NFS3ERR_EXIST`.
  - `RENAME`: a silly-rename target (`fn is_silly_rename_name(name: &str) -> bool`: Linux
    `.nfs` + hex digits, macOS `.nfs.` + hex `.` hex; unit-tested with names from the clients'
    sources) → below. Otherwise: save and close the source's write session; close the sessions
    below a renamed folder the same way; run the core's `rename`; release a replaced target's
    read and write sessions without a save (its inode is an orphan, so its id answers `STALE`).
  - Silly rename: make sure the file has a write session (opened write-only, saving nothing);
    then the core's `unlink` of the source; mark the file "held" (no idle close; its id keeps
    answering); map the `.nfs` name in that folder to it for `LOOKUP`/`GETATTR`. A read
    session the file had stays and serves `READ`s until the file's first `WRITE` after the
    rename, as a FUSE read handle keeps working after `rm` (the old version may be gone from
    the server once the queued delete lands). From the first `WRITE` on, `READ`s go through a
    read session opened while the write state exists (the buffer; its holes are fetched as on
    FUSE, with FUSE's limit). The client's
    `REMOVE` of the name releases the sessions (the core discards the buffer) and answers
    `NFS3_OK`.
  - `REMOVE`: core `unlink` (or `rmdir` for a folder), then release the file's read and write
    sessions with no save.
  - `SETATTR`: size through the file's write session; mode, owner and times accepted and
    ignored. `SYMLINK` → `NFS3ERR_PERM`.
  - `NfsMount::shutdown(&self, deadline: Duration) -> ShutdownReport`: `core.shutdown(deadline)`
    (it saves every live write and sends the queue, as on FUSE), then release every session
    (nothing left to save) and drop the listings. `NfsMount` implements `ShutdownCore` with it.

- [ ] **Step 1: Write the failing tests** in `tests/it/nfs_write.rs` (trait calls, no kernel;
  saves counted from the server's change list; a short `save_idle` with the core's hold seams
  where order matters): `nfs_quiet_writer_is_saved_once_through_group_commit`,
  `nfs_idle_timer_counts_from_the_last_write_finishing` (hold a `WRITE`'s answer past the idle
  time: no save until it finishes plus the idle time),
  `nfs_write_during_an_idle_close_is_saved_too`,
  `nfs_save_happens_before_rename` (`CreateHow::Exclusive` of `index.lock`, `WRITE`, `RENAME` to
  `index`: the server has `index` with the bytes, no `index.lock`),
  `nfs_folder_rename_saves_the_files_written_below_it`,
  `nfs_rename_over_a_file_with_a_session_does_not_upload_the_target`,
  `nfs_rename_over_a_read_file_serves_the_new_content`,
  `nfs_remove_with_a_session_uploads_nothing`,
  `nfs_deleted_open_file_never_uploads` (`READ`, rename to `.nfs0000000000000001000000a1`,
  after `send_queue_and_wait` a `READ` of bytes never written still returns them, then
  `WRITE`s, `READ` returns them, `REMOVE` answers OK; the server has neither name and no new
  version), `nfs_write_over_a_newer_save_is_refused` (`READ` the file, another client saves,
  wait past freshness, partial `WRITE`, idle close: an `ESTALE` line in the errors file, the
  server keeps the other save), `nfs_read_write_read_returns_the_written_bytes`,
  `nfs_unchecked_create_of_a_new_name`, `nfs_unchecked_create_of_an_existing_file_keeps_its_content`,
  `nfs_unchecked_create_with_size_zero_cuts_it`, `nfs_guarded_create_of_an_existing_name_is_exist`,
  `nfs_exclusive_create_of_an_existing_name_is_exist`, `nfs_create_over_a_folder_is_exist`,
  `nfs_exclusive_create_of_a_lock_file_claims_it_at_once`, `nfs_setattr_mode_0444_is_accepted`,
  `nfs_symlink_is_perm`, `nfs_shutdown_saves_queued_and_open_files`, and unit tests of
  `is_silly_rename_name`.
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --test it nfs_write::`; expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the filter, then the whole `cargo test -p mindmount-mount --test it`.
- [ ] **Step 5: Commit** `feat(mount): the NFS backend saves quiet files and handles renames and open deletes`.

---

### Task 7: The runner, mount options, the mount table and `--backend`

**Files:**
- Create: `src/nfs/{options,mount_table,runner}.rs`
- Modify: `crates/mindmount-cli/Cargo.toml` (`mindmount-mount` and `toml` under
  `[target.'cfg(unix)'.dependencies]`), `crates/mindmount-cli/src/{main,mount}.rs`, `Cargo.lock`
- Test: unit tests in the new files and in `crates/mindmount-cli/src/mount.rs`

**Interfaces:**
- Consumes: Task 6's `NfsMount` and its `ShutdownCore`; Task 2's `handle_until` and
  `with_export_name`; Task 3's `Os`, `Backend`.
- Produces:
  - `options::mount_options(os: Os, port: u16, attr_ttl: Duration, read_only: bool) -> String`
    (values from Global Constraints; `actimeo` = `attr_ttl` rounded up to whole seconds, at
    least 1); `options::mount_source(port: u16) -> String` = `127.0.0.1:/mindmount-<port>`.
  - `mount_table::at_mount_point(entries: &[MountEntry], mountpoint: &Path) -> AtMountPoint`,
    pure, with `MountEntry { source: String, target: PathBuf, fstype: String }` and
    `enum AtMountPoint { Nothing, LoopbackNfs { port: u16 }, Other { description: String } }`
    (port parsed from the `/mindmount-<port>` source). `mount_table::read() ->
    io::Result<Vec<MountEntry>>`: `/proc/self/mountinfo` on Linux (parser pure, unit-tested on
    samples), `getmntinfo(MNT_NOWAIT)` `f_mntfromname`/`f_mntonname`/`f_fstypename` on macOS
    (a thin wrapper). Never touches the mount point.
  - `runner::run(mountpoint: &Path, config: MountConfig, client: Client) -> io::Result<()>`
    (`cfg(unix)`), following spec §The runner: start-up check (stale `LoopbackNfs` whose port
    refuses a TCP connect → `umount -f` (macOS) / `umount -l` (Linux); live → `already mounted
    at <path>`; `Other` → refuse naming it); core with `NoopNotifier`; feed; bind
    `127.0.0.1:0`, export `/mindmount-<port>`; run `/sbin/mount_nfs -o <opts> <source> <dir>`
    (macOS) or `mount -t nfs -o <opts> <source> <dir>` (Linux); a failure prints
    `mount_nfs failed: <stderr>` (macOS) or `mount -t nfs failed: <stderr>` (Linux, adding
    `needs root or CAP_SYS_ADMIN` on `EPERM`, and `install nfs-common (mount.nfs)` when the
    helper is missing) and exits 1; poll the mount table every 1 s; shutdown order unmount →
    `ShutdownCore::shutdown(flush deadline)` → late pass with what is left → stop feed and
    server; macOS `EBUSY` logs `the mount is in use; close the programs using it, or press
    Ctrl-C again` and keeps serving; a second signal: macOS `umount -f` bounded to 5 s, then
    exit status 1 with the failed count. The order is generic over small traits and tested
    with fakes, as the FUSE runner is.
  - CLI: `--backend fuse|nfs` (a CLI-side `clap::ValueEnum` mapped to `Backend`; default
    `Backend::default_for(Os::current())`); `pub fn check_backend(os: Os, backend: Backend) ->
    Result<(), String>` (the refusal text for `MacOs` + `Fuse`); `--cache-dir` becomes
    `Option<PathBuf>`, default from `fn default_cache_dir(os: Os, home: Option<&Path>) ->
    PathBuf`; on macOS, after creating the mount point, `fn check_owner(os: Os, owner_uid: u32,
    uid: u32, path: &Path) -> Result<(), String>` (`the mount point must be a folder you own:
    <path>`); `config.use_backend(backend)` before `config.apply`. The `mount` module and
    `Command::Mount` are `cfg(unix)`; the FUSE runner call stays `cfg(target_os = "linux")`;
    the help text no longer says "Linux, FUSE".

- [ ] **Step 1: Write failing tests:** `options_for_linux`, `options_for_macos`,
  `actimeo_rounds_up_and_is_at_least_one`, `read_only_adds_ro_or_rdonly`,
  `mount_source_names_the_port`, `mountinfo_finds_a_loopback_nfs_mount_and_its_port`,
  `mountinfo_reports_other_mounts`, `mountinfo_with_nothing_mounted`,
  `macos_entries_find_a_loopback_nfs_mount` (pure, with `f_mntfromname`-shaped samples);
  runner fakes: `a_signal_unmounts_then_saves_then_stops`, `an_external_umount_only_saves`,
  `a_busy_macos_unmount_keeps_serving`, `a_second_signal_forces_exit`,
  `a_stale_loopback_mount_is_cleared_at_start`, `a_live_loopback_mount_is_refused`,
  `another_mount_is_refused`; CLI: `macos_refuses_the_fuse_backend` (`check_backend`),
  `cache_dir_default_per_os`, `owner_check_refuses_a_folder_of_another_user`,
  `nfs_backend_uses_the_macos_names`.
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --lib -- nfs::` and
  `cargo test -p mindmount-cli --bins`; expected FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** both (PASS); `cargo clippy --all-targets -- -D warnings`; the CLI
  dependency check from `AGENTS.md`.
- [ ] **Step 5: Commit** `feat(cli): mindmount mount --backend nfs`.

---

### Task 8: The Linux e2e gate

**Files:**
- Modify: `Dockerfile` (stage `mount-nfs`: `FROM mount`, plus `nfs-common`; `mount` unchanged),
  `docker/mount-e2e/docker-compose.yaml` (service `mount-nfs`; the runner gets
  `additional_contexts: { bench-npm: ../mount-bench/fixtures/npm/v1 }`),
  `docker/mount-e2e/runner.Dockerfile` (`nodejs`, `npm`, `pv`; copy the bench's v1
  `package.json` and `package-lock.json` from `bench-npm` and fill `/npm-cache` at build time
  with `npm ci --prefer-offline --cache /npm-cache` and the bench's flags, as
  `docker/mount-bench/fixtures/prepare.sh` does), `docker/mount-e2e/run.sh` (build
  `mount-nfs`), `docker/mount-e2e/tests/conftest.py` (`MOUNT_NFS = "/share/nfs/fs"`),
  `docker/mount/cleanup-share.sh` (also `umount -l` each `/share/*/fs`, so a dead NFS mount
  cannot hang the `rm`), `.github/workflows/ci.yml` (`sudo modprobe nfs` before the e2e in the
  `mount-e2e` job)
- Create: `docker/mount-e2e/nfs.toml` (the bench's `rejected_names`, with a comment pointing at
  `docker/mount-bench/mount.toml`), `docker/mount-e2e/tests/test_nfs.py`

**Interfaces:**
- Consumes: Task 7's CLI.
- Produces: the `mount-nfs` sidecar: `command: ["--server", "http://mindmount:7070", "mount",
  "/share/nfs/fs", "--backend", "nfs", "--config", "/nfs.toml", "--uid", "1000", "--gid",
  "1000"]`, `cap_add: [SYS_ADMIN]`, `security_opt: [apparmor:unconfined]` (or `privileged:
  true` only if Task 1 recorded the need, with the reason as a comment), the FUSE sidecars'
  share propagation, healthcheck `cat /share/nfs/fs/.mindmount/status`; the runner
  `depends_on` it.

- [ ] **Step 1: Write `test_nfs.py`** (each test in its own folder, as `test_behaviour.py`'s
  `folder` fixture does): `test_ls_cat_grep_find` (includes a folder of 3,000 files: every name
  once), `test_create_edit_rename_delete`, `test_editor_style_save` (temp file, `fsync`,
  `os.replace`; the server has the new bytes after the idle time),
  `test_git_clone_status_commit` (clone a bare repository the test makes under `/tmp`; edit,
  `git add`, `git commit`; `git status` clean; the commit's files readable through the API),
  `test_npm_install_offline` (copy the v1 lockfile; `npm ci --offline --no-audit --no-fund
  --ignore-scripts --no-bin-links --cache /npm-cache`; `node -e "require('<a package in the
  lockfile>')"` succeeds), `test_change_through_the_api_shows` (prints the delay; asserts only
  under 10 s), `test_local_only_names_stay_off_the_server` (`.DS_Store`, `._x`, `.Trashes/x`
  readable on the mount; 404 through the API),
  `test_deleted_open_file_never_reaches_the_server` (open, unlink, write, close; the server has
  no `.nfs*` entry), `test_slow_writer_versions` (`pv -L 512k` of 4 MiB into a file; prints the
  number of versions in its history; asserts only ≥ 1).
- [ ] **Step 2: Run** `docker/mount-e2e/run.sh -k test_nfs` in the background; wait for its
  notice. Fix what fails in Tasks 4–7's code, each bug with a core test.
- [ ] **Step 3: Report at once.** Send the team lead the measured delay and the slow writer's
  versions per file (owner decision 4's "does it feel right"); go on unless told otherwise.
- [ ] **Step 4: Commit** `test(e2e): the NFS backend's workloads in Docker`.

---

### Task 9: The macOS smoke job

**Files:**
- Create: `.github/workflows/macos-smoke.yml`, `.github/scripts/macos-smoke.sh`

**Interfaces:**
- Produces: job `macos-smoke` on `macos-latest`, `timeout-minutes` set (the privacy approval
  can hang forever); triggers `push` to `main`, `workflow_dispatch`, and `pull_request` with
  `paths`: `crates/mindmount-nfs/**`, `crates/mindmount-mount/**`, `crates/mindmount-cli/**`,
  `crates/mindmount-client/**`, `crates/mindmount-proto/**`, `Cargo.toml`, `Cargo.lock`,
  `.github/workflows/macos-smoke.yml`, `.github/scripts/macos-smoke.sh`.

- [ ] **Step 1: Write the script.** `cargo build --locked -p mindmount-cli -p mindmount-server`;
  `brew install postgresql@17`, start it, create the database; download
  `rustfs-macos-aarch64-v1.0.4.zip` and the release's `SHA256SUMS`, check (fail on mismatch),
  start it with a bucket folder; `mindmount-server migrate`, then `serve` in open mode (the e2e
  compose file's environment is the reference); `mkdir ~/mnt`; start `mindmount mount ~/mnt
  --backend nfs` in the background as the runner user, logging to a file; wait for
  `~/mnt/.mindmount/status`. If the mount exits and its log holds `mount_nfs failed:`, print
  `::warning::macOS could not mount NFS: <that line>` and exit 0. Otherwise: write a file, read
  it back, `git init`, `add`, `commit`, `git status` clean, write `.DS_Store` and check the API
  has no such file, `kill -INT` the mount, wait for exit 0, check `~/mnt` is gone from `mount`
  output. Any failure there exits 1.
- [ ] **Step 2: Check** the script with `bash -n` (and `shellcheck` if present), the workflow
  with `actionlint` if present. It runs only on GitHub; the PR's first run is its real test.
- [ ] **Step 3: Commit** `ci: a macOS smoke test of the NFS mount`.

---

### Task 10: Docs and glossary

**Files:**
- Create: `docs/guide/macos.md`
- Modify: `docs/guide/mount.md`, `docs/guide/README.md`, `README.md`,
  `docs/specs/2026-10-24-mindmount-mount-design.md`, `docs/glossary.md`, `AGENTS.md`

- [ ] **Step 1: `docs/guide/macos.md`**: build from source; `mindmount mount ~/work/fs`; stop
  with Ctrl-C or `umount`; every item of spec §What differs on NFS with the measured numbers
  from Tasks 1 and 8 (freshness, versions per file for a slow writer, time to `EIO`); the
  privacy approval (Full Disk Access if the first `ls` hangs); `.DS_Store` and `._*`;
  `.nfs<hex>` names; npm's `--no-bin-links` and, for packages with a `.cache` folder, the
  benchmark's `rejected_names`; Unicode names.
- [ ] **Step 2: `docs/guide/mount.md`**: `--backend`, `local_only_names`, `nfs_save_idle_ms`,
  the macOS cache folder; "Linux only" sentences changed. `README.md`: macOS where Linux is
  named. Guide index: the new page.
- [ ] **Step 3: Mount spec**: "Non-goals" no longer says the mount is Linux only; a short "NFS
  backend" section pointing at `docs/specs/2026-11-19-macos-mount.md`.
- [ ] **Step 4: Glossary**: add **Backend**, **Local-only name**, **Write session**, **Read
  session**; change **Mount** (Linux through FUSE, macOS through NFS), **Save** and **Dirty
  file** (on `nfs` a save happens after the idle time, not at `close`).
- [ ] **Step 5: `AGENTS.md`**: the crate table gets `mindmount-nfs`; the `mindmount-mount` row
  names the NFS backend; the commands list names the macOS smoke workflow.
- [ ] **Step 6: Check the branch's own files** (older specs on `main` already name the notes
  folder; they are not this work's):
  `git diff --name-only origin/main.. | xargs git grep -n -e 'docs/product' --` prints nothing;
  `git diff origin/main.. -- . ':!Cargo.lock' | grep -nE '^\+.*[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+\.[A-Za-z.]{2,}'`
  prints nothing (no email addresses); no item codes in the added text.
- [ ] **Step 7: Commit** `docs: the macOS mount`.

---

### Task 11: Whole-branch verification

- [ ] **Step 1:** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; the
  CLI dependency check from `AGENTS.md`. All clean.
- [ ] **Step 2:** `cargo test --workspace` in the background; wait for the notice. All pass.
- [ ] **Step 3:** `docker/mount-e2e/run.sh` (FUSE and NFS) in the background; wait. All pass;
  `known-pjdfstest-failures.txt` unchanged.
- [ ] **Step 4:** `git diff <verbatim commit> -- crates/mindmount-nfs` is our whole change set
  to the vendored code.
- [ ] **Step 5:** Ask the team lead to push the branch for the PR; the PR's `macos-smoke` run
  is the first macOS compile. A red run for a compile reason is a fix on the branch, not the
  "cannot mount NFS" warning; say which it was in the report.
- [ ] **Step 6:** Report the numbers (freshness, versions per file, time to `EIO`) and the
  decisions made during the build to the team lead for the PR.
