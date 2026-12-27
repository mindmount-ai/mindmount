# File history

Back to the [docs index](README.md).

History is off until an admin turns it on for a folder. In a folder whose history is on, every
change of a file (save, create, delete, move, restore) is kept as a **version**, and the folder
can be read, listed, compared and restored as it was at any moment inside its history window.
Nothing else keeps history, and nothing else gets slower.

- **Policy and window.** `mindmount anchor set /work --history on --window-days 30` (`PUT
  /v1/anchors {path, history, window_days}`; `fs:admin`). `on`, `off` or `inherit`; a subfolder
  can override its parent. The window is 1 to 365 days (30 by default): a version is kept that
  long after the state it recorded ended, and the version that was current at the window's
  start is kept too. Turning history on writes a first version for every file already there
  (over `limits.max_subtree_nodes` entries below the folder the request is refused: turn it on
  per subfolder).
  Turning it off removes nothing: versions age out under their own window. `anchor ls /work`
  shows each anchor's policy, start, version count and bytes in Postgres and in S3.
- **What a version is.** Each version holds its own content: a copy of the inline bytes, or a
  copy of the live file's manifest (its chunks are shared and never copied in S3, and a chunk's
  object is deleted only once no file and no version holds its id). Saves by the same
  principal and actor in the same clock minute merge into one version, and a save that
  changes nothing makes none; the audit log still records every save. A move, a delete and a
  restore are versions too. A file renamed over another, as many editors save, is a save of the
  file it replaces, so that file's history goes on.
- **Reading the past.** A moment is a change id or an RFC 3339 time. `mindmount history
  <path>` lists the versions of the file now at the path, following renames; for a folder (or
  with `-r`) it shows the change log, and an empty log prints a notice. Each row names who did
  it: `alice`, or `alice via claude-code` when a token's `act` claim named an actor (see
  [Authentication](authentication.md#who-did-what)). `--principal NAME` or `--actor NAME`
  lists the change log instead, also for a file: `mindmount history -r / --actor claude-code`
  shows everything that agent did. `show <path> --at <moment>` prints a file as it was, or
  lists a folder as it was (one level: its direct files and folders); `diff <path> --at
  <moment> [--to <moment>]` compares two moments. The same
  over HTTP: `GET /v1/files/{path}?at=`, `/v1/stat?at=` and `/v1/list?at=`, `GET /v1/versions`.
  A path reused by another file reads the file that was there at that moment. A moment where
  the state had ended (a delete, a move out of versioned folders) answers `404`, never an older
  state. A folder view is refused where history did not cover the moment (before the history
  start, after it was turned off, or where it was never on), so a view is never partial.
  `stat?at=` of the folder whose anchor turns history on, when its parent is not versioned,
  answers `404` (no folder row is kept for it); `list?at=` of it, or `show`, works. `list?at=`
  of a folder that did not exist at that moment may answer an empty listing rather than `404`.
- **Restore.** `mindmount restore <path> --at <moment> [--to <path>]` writes the file as it was
  back, as a new version (history is never rewritten, so a restore can be undone). A file
  deleted since comes back as itself, with its history. A taken destination is `409` unless
  `--to` names another path or `--overwrite` is given. A folder restore is all or nothing: in
  folders whose history is on it writes back changed files, returns deleted ones and deletes
  files that did not exist then (recoverably); in a folder without history it only returns files
  where the path is free. A link, an anchor or a path the restore needs that something else
  holds refuses the whole restore. It writes at most `limits.history.max_restore_files` (1,000)
  files.
- **Access after a restore.** A deleted file never comes back open to more people than when it was
  deleted. One that had its own ACL gets it back, also with `--to`. One that took its folder's ACL does
  so again, if that folder still has its ACL or a tighter one. Otherwise it gets its own copy of that
  ACL. With `--to` such a file takes the ACL of the new place, as with `mv`.

  Example: only Alice reads `/priv`, and the folder was deleted. `mindmount restore /priv/f --at ...`
  brings `f` back with its own copy: only Alice reads it, but a new file in `/priv` is open to whoever
  reads the folder above. `mindmount restore /priv --at ...` also brings the folder's ACL back, so new
  files are private too.

  A folder's ACL cannot come back where files or an anchor made since hold the path; then each file gets
  a copy, and later changes to the folder's ACL do not reach those files. To get the folder's ACL back,
  move what is there away first, then restore the folder. `mindmount acl clear <file>` removes a copy
  that you no longer want. The restore refuses (`409`) to write a private file's old content into a
  different file that more people can read.
- **What does not come back:** links, history policies, metadata and external keys.
- **Purge.** `mindmount anchor purge <path> [--before <moment>]` removes history at or below a
  path, never a file's newest version. It is an admin action, and a purge of `/` holds the path
  lock and blocks writes in the tenant while it runs (bounded by `limits.max_subtree_nodes`
  versions), and its candidate scan reads every node id of the tenant before that cap applies. A purge that removes only folder records answers `versions: 0`.
- **Anchors that carry history.** An anchor that has a history start or end stays an inherit
  anchor when `DELETE /v1/anchors` or `DELETE /v1/acl` removes its policy or ACL, so a folder
  view before or after its history is still refused; deleting it again answers `204` and
  changes nothing else.
- **Who sees it.** A file's history follows the file's current access, as in Google Drive:
  whoever may read the file now sees all its versions, wherever they were written. For a deleted
  file, anyone who may read the ACL carrier recorded on its delete (its folder's, or its own when
  the file had its own ACL), while that carrier exists; once it is gone, only admins. Past folders follow the same rule. The change log (`/v1/changes`) is
  the audit log and keeps its own rule: a row is visible when the caller can read where it was
  recorded and where the node is now. The scopes: `fs:history` (the log and version lists:
  who, when, what, path, size, hash, no content), `fs:versions` (old content: `at` reads,
  diffs, point-in-time listings, restore; implies `fs:history`) and `fs:admin` (policy, purge;
  implies both). `fs:read` alone shows no history, so mint tokens with the scopes the work
  needs, for example `--scope "fs:read fs:write fs:history fs:versions"`. A token's `paths`
  apply to every path a history answer shows, for admins too.
- **Config.** `limits.history.max_restore_files` (1,000) caps a folder restore;
  `jobs.object_delete_interval_secs` (60) sets how often the delete worker runs (see [Production setup](production.md#production-setup), "Background jobs").
  Expiry runs in `maintenance`.
