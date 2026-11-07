<!--
PR title: a conventional commit, `type(scope): what changed` in plain words.
Types: feat (new behaviour), fix (a bug), refactor (same behaviour, better code),
chore (tooling, CI, docs, dependencies). Example: `feat(cli): acl and settings commands`.
A PR that touches several scopes leaves the scope out: `fix: horizontal fixes`.
-->

## What

<!-- What changes, in a few plain sentences. Link the spec or plan in docs/ if there is one. -->

## Why

<!-- The problem or the decision behind it. -->

## Approach

<!-- The key decisions, and why each was chosen over the alternatives. One bullet per decision:
     "<decision>, rather than <alternative>, because <reason>." -->

## Changes

<!-- The important changes at a high level, grouped by crate or area. Skip mechanical edits. -->

## Checklist

- [ ] Mount behaviour change: core test in `crates/agent-fs-mount/tests/it/`, e2e test in
      `docker/mount-e2e/tests/` if the kernel path matters, mount spec and README "Mount" updated
- [ ] pjdfstest results changed: `docker/mount-e2e/known-pjdfstest-failures.txt` updated, each line with its reason
- [ ] Schema change: a new file in `migrations/`, no applied migration edited
- [ ] New integration tests are modules in the crate's `tests/it`, not new test binaries
- [ ] No credentials in code or logs; no Ventos names in code
