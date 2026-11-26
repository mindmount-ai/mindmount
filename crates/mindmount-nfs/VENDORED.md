https://github.com/huggingface/nfsserve
327b45530f04664da678297ce2568c47bf3fbf81

Changes from upstream (the crate's first commit is the starting point; `git diff` against it
shows everything):

- `authors` removed from `Cargo.toml`.
- No `#![allow(dead_code)]`: the RFC constants and types nothing uses are deleted.
- `NFSTcp` (trait with one implementation) is gone; `NFSTcpListener` has `get_listen_port`,
  `with_export_name`, `bind` and `handle_until` as plain methods. The mount-listener signal
  (`set_mount_listener`) is gone: nothing sets it.
- `SYMLINK` always answers `NFS3ERR_PERM` (as `LINK` and `MKNOD` do, and as the FUSE mount does
  with `EPERM`); `NFSFileSystem` has no `symlink` method.
- Our own additions: `CreateHow`, readdir cookies and verifiers, `handle_until` with its accept
  retry, and the handler tests.

`LICENSE` is upstream's and stays with its copyright lines.
