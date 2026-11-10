# Launch readiness: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `D1` (see `2026-11-10-v0.1-roadmap.md`). It also owns the "First mount" gate of `G1`.
**Depends on:** `A1`, `T1`, `P1`, `MT5`. The licence, DCO and community files (section 2) have no
dependency and land first: `P1` packs `LICENSE` and `NOTICE` into every artifact.

## Problem

The repository is built for the people who wrote it:

- `README.md` is 642 lines and opens with "A multi-tenant file service for AI agents. Files,
  folders, and links live in Postgres and S3-compatible storage behind one HTTP API...". It
  describes mechanics, not the product. Its first command is `docker compose up` in open
  mode with `curl`; nothing in it shows a mount, an ACL or the audit log working.
- The mount, the product's point, appears at line 337. The Kubernetes and sidecar sections
  mention an internal platform (`docs/ventos-integration.md`).
- There is no `LICENSE`, `NOTICE`, `CONTRIBUTING.md`, `SECURITY.md`, issue templates, code of
  conduct, or docs site. Crates have no `license` field. Contributions have no sign-off rule.
- No document says what the security model is, how a token issuer is built, or what, if
  anything, is sent to the project (telemetry, `T1`).
- There is no example, no demo and no measured path from nothing to a first mount. Gate
  `G1` ("First mount") needs one: under 15 minutes, using only the quickstart.

## Goals

- The README opens with the tagline and the headline, then a 30-second demo GIF, then a
  quickstart that reaches a first mount.
- A new user goes from nothing to an agent reading a mounted folder in **under 15 minutes**,
  using only the quickstart (gate `G1`, "First mount", tested by someone who did not write it).
- Examples for three audiences: Claude Code, a platform that embeds the mount, an OKF bundle.
- A docs site on GitHub Pages that holds everything the README no longer carries.
- The legal and community files a public Apache-2.0 project needs, with DCO enforced in CI.
- Security model, issuer patterns and telemetry documented.

Owner decisions (2026-11-10) used here as fixed:

| Item | Decision |
|---|---|
| Licence | Apache-2.0 for the core |
| Contributions | DCO (`Signed-off-by`), no CLA |
| Tagline | "A shared drive for your AI agents." |
| Headline | "Mount your company's knowledge into every agent: grep, ls and glob, with permissions and an audit log." |
| Demo | 30-second GIF: two agents with different roles mount the same folder; one sees `/finance` and one does not; each picks up that folder's `AGENTS.md`; `history` shows which agent changed what |
| Launch sequence | context only (soft launch, Show HN, Product Hunt, technical posts); not a deliverable of this spec |

## Non-goals

- No marketing copy beyond the two lines above and plain descriptions. No launch posts.
- No web console, no hosted service pages, no pricing page (roadmap: paid edition later).
- No per-file licence headers (SPDX comments in every source file). The crate `license` field
  and the repository `LICENSE` suffice.
- No translation, no versioned docs per release for v0.1 (the site tracks `main`, with a banner
  naming the version it describes).

## Design

### 1. The README

Target length: about 120 lines. The new README:

1. Name, tagline, headline (the two owner lines, verbatim), badges (CI, licence, release).
2. The demo GIF (`docs/assets/demo.gif`, section 4), with a `<video>`-free fallback link to
   a recorded terminal session in the docs site.
3. "What it is" in four bullets: a server over Postgres and S3 with per-folder ACLs and an
   audit log; mounts as a folder on Linux (FUSE) and macOS (NFS); agents use ordinary tools;
   tokens come from your own issuer (identity is neutral, the issuer decides what `sub` means).
4. Quickstart: the five commands of section 3, nothing else.
5. "How it works": one diagram (agent, mount, server, Postgres, S3) and the trust boundary: the
   sandbox holds no token; the sidecar holds it.
6. Examples: three links (section 5).
7. Docs: a link to the site and the short list of pages.
8. Status: "pre-1.0": what works (Linux FUSE, macOS NFS, the server), what does not (Windows, hard
   links), and the performance claim in one line with a link to the newest report in
   `docs/benchmarks/` (never numbers copied into the README that a report can contradict).
9. Licence (Apache-2.0), contributing (DCO), security (`SECURITY.md`), telemetry (one sentence and a
   link, section 9).

**What to keep, move or rewrite** (current sections of `README.md`, by heading):

| Current section | Action | New home |
|---|---|---|
| Opening paragraph | rewrite | README top (tagline, headline) |
| Quickstart (`docker compose up`, `curl`) | rewrite | README quickstart; the `curl` flow moves to site "API quickstart" |
| Authentication, Development tokens | move, then split | site "Auth and issuers" and "Issuer patterns" (section 7) |
| CLI | move | site "CLI reference" (generated from `--help` in CI, section 6) |
| Concepts | move | site "Concepts" (a short version in README "What it is") |
| API | move | site "API reference" rendered from the server's OpenAPI document (`crates/agent-fs-server/src/openapi.rs`) |
| Configuration | move | site "Configuration"; `agent-fs.example.toml` stays and is linked |
| Production setup | move | site "Operating a server", including the Postgres settings of `B1` |
| Performance | move, rewrite | site "Performance", pointing at the dated reports |
| Mount, The status folder, Shutdown, Mount settings | move | site "The mount" |
| Running the mount as a sidecar, Kubernetes | move | site "Deploying the mount"; the `docs/ventos-integration.md` link is replaced by the platform example (section 5) |
| Mount limitations | move, keep prominent | site "The mount: limitations", and the status bullets in README |
| Mount benchmark | move | into a dated report under `docs/benchmarks/` (its table is a 2026-10-25 measurement) |
| Development | move | `CONTRIBUTING.md` |

`CLAUDE.md` says mount behaviour changes update "the README 'Mount' section". After this item that
means the site page `docs/site/src/mount.md`; `CLAUDE.md` is edited in the same PR. Because the
README stops holding the details, a CI link check (section 6) keeps the pointers honest.

`docs/ventos-integration.md` is an idea document about one platform. It is rewritten as the generic
platform example's explanation (section 5) and the file is removed in that PR, so no product name
of a specific company stays in public docs unless the owner wants it.

### 2. Legal and community files

| File | Content |
|---|---|
| `LICENSE` | Apache License 2.0, unmodified text. |
| `NOTICE` | The project name and copyright line, then third-party notices that need one (below). |
| `CONTRIBUTING.md` | How to build and test (`cargo fmt`, `clippy`, `cargo test --workspace` with Docker, `docker/dev/linux-check.sh`, `docker/mount-e2e/run.sh`), the Rust and Docker rules from `CLAUDE.md` that apply to a human contributor (never mount on a macOS host; throwaway compose projects), where specs and plans live, the PR template, commit message style (`type(scope): what changed`), and the **DCO**: every commit carries `Signed-off-by: Name <email>` (`git commit -s`), with the text of the Developer Certificate of Origin 1.1 included in `DCO` at the repository root. |
| `DCO` | The Developer Certificate of Origin 1.1 text. |
| `SECURITY.md` | Report vulnerabilities privately through GitHub's private vulnerability reporting (enabled in the repository settings), not an issue. States what is in scope (the server, the mount, the CLI, the release artifacts), the supported versions (the latest release while pre-1.0), what a report should contain, and that the project acknowledges receipt and keeps the reporter informed. Links the security model (section 8). |
| `CODE_OF_CONDUCT.md` | Contributor Covenant 2.1, with the maintainer contact. Not on the owner's list; added as a default because public repositories are asked for one. |
| `.github/ISSUE_TEMPLATE/bug_report.yml` | Form: version (`--version` output), component (server, mount, CLI), OS and mount backend, what happened, what was expected, minimal steps, logs (with a warning not to paste tokens). |
| `.github/ISSUE_TEMPLATE/feature_request.yml` | Form: the problem first, then the proposal, then alternatives. |
| `.github/ISSUE_TEMPLATE/config.yml` | `blank_issues_enabled: false`; contact links to Discussions (questions, ideas) and to the private security advisory form. |
| `.github/pull_request_template.md` | Exists; add a checklist line "commits are signed off (`git commit -s`)" and "docs updated". |
| `.github/CODEOWNERS` | The maintainer for `*`; extra review on `migrations/`, `crates/*-server/src/auth/`, `.github/workflows/`. |
| GitHub Discussions | Enabled, categories: Announcements (maintainers only), Q&A, Ideas, Show and tell. Seeded with one pinned welcome post (how to get help, where bugs go). A repository setting, listed in the PR description for the owner to switch on. |

**Licence metadata.** Every `crates/*/Cargo.toml` gets `license = "Apache-2.0"` through
`[workspace.package]` (`license.workspace = true`), and `description` and `repository`. The
container images and release tarballs include `LICENSE` and `NOTICE` (`P1`).

**Third-party notices (`NOTICE`).** The owner's list says "vendored `fuser` MIT, `nfsserve`
BSD-3". Neither is vendored in this repository today: `fuser` is a crates.io dependency
(`fuser = "=0.18.0"` in `crates/agent-fs-mount/Cargo.toml`, Linux only) and `nfsserve` arrives with
`N1`. They are still named in `NOTICE` because they are linked into the mount binary and both
licences require their notice to travel with binaries. If either is ever copied into the tree,
it goes under `third_party/<name>/` with its own `LICENSE`. The complete, generated list of all
dependency licences ships separately: `cargo about` (or `cargo deny` plus `cargo-license`)
produces `THIRD-PARTY-LICENSES.html` in the release job (`P1`); `NOTICE` carries only the
notable direct ones. `NOTICE` is regenerated by hand per release from `cargo deny list`.

**Dependency licence policy.** A `deny.toml` (cargo-deny) allows Apache-2.0, MIT, BSD-2/3,
ISC, Unicode-3.0, Zlib, MPL-2.0 and similar permissive licences, and denies GPL and AGPL
dependencies, because the core is Apache-2.0 and a future commercial edition links it. A CI job
runs `cargo deny check licenses advisories bans`. (Advisories also gives a security signal for
`SECURITY.md`.)

**DCO enforcement in CI.** A workflow `.github/workflows/dco.yml` on `pull_request` runs a
script (`scripts/check-dco.sh`) that, for each commit in `base..head` that is not a merge
commit, requires a `Signed-off-by:` trailer whose email matches the commit's author email, and
fails with the command to fix it (`git rebase --signoff`). No GitHub App is used, so the check is
in-repo and reviewable. A required status check in the branch protection rules (setting, listed in
the PR). Merge commits made by GitHub's "Merge" button are exempt; the repository uses squash
merges, and the squash commit gets the PR author's sign-off by the PR body convention: the
squash message must contain the trailer, so the check also runs on `push` to `main`
for the head commit and the owner is told if it fails.

**Conflict with the agent commit footer.** `CLAUDE.md` tells agents to end commit messages with
`Co-Authored-By: ...`. A DCO `Signed-off-by` is a human's certification, so an agent never writes
one in its own name. Agent-made commits get the owner's sign-off through `git commit -s` with the
owner's configured git identity, and keep the `Co-Authored-By` line. `CLAUDE.md` is updated to say
so (the "Git" rule). See open question 2.

**Pre-existing commits.** Commits already on `main` before the DCO rule are not rewritten; the
check applies to commits in PRs after the rule lands.

### 3. The quickstart (under 15 minutes)

**Path:** a Linux machine or a Mac with Docker, no Rust toolchain, no clone required beyond one
folder. It reaches a first mount of a folder, run as in the product: the mount in a sidecar
container, the agent's workload in another, sharing the folder.

1. Fetch the reference compose project of `P1` (`deploy/compose/`): `curl -L` of a release asset
   `quickstart.tar.gz`, or `git clone` of the repository.
2. `docker compose --profile dev-s3 --profile mount-sidecar up -d --wait` (the profiles of `P1`:
   s3mock instead of a bucket, and the mount sidecar). Starts Postgres with the production
   settings, runs migrations and the role setup, starts the server in `jwt` mode with a
   generated development key pair.
3. Mint a token for an agent: `docker compose run --rm server token mint --key <issuer key> --tenant demo
   --sub agent-1 --groups finance` (`--scope` defaults to the development scope) and put it where the mount reads it (`--token-file`). One command in
   the doc, not three.
4. The mount sidecar starts; `docker compose exec workload ls /workspace/fs`.
5. Write and read a file, then `docker compose exec workload agent-fs history /` (the CLI image) to
   see the audit entry.

Rules for the quickstart text:

- Every shell block in `docs/site/src/quickstart.md` is a tested block (a fenced block tagged
  `bash quickstart`). CI extracts them in order (`scripts/run-quickstart.sh`) and runs them in a
  throwaway compose project (CLAUDE.md "Docker hygiene": its own project name, `down -v` in a trap),
  asserting the last block's output contains the written file. A doc that no longer matches the
  code fails CI.
- The macOS path (`brew install`, mount with the NFS backend, `N1`) is a second page, "Quickstart
  on macOS", with the server in Docker and the mount on the host. It is **written** and checked by
  the tester on a real Mac; CLAUDE.md forbids agents from mounting on the macOS host, so CI does
  not run it. The Linux path is the one the gate time is measured on; the macOS timing is recorded
  by the owner (open question 3).
- The page states the prerequisites first (Docker 24+, 2 GB free RAM, a shared mount directory on
  Docker Desktop is under `/var/lib/docker/...`, from the README's sidecar notes), then the steps,
  then "what you just did" in three sentences, then "next": the demo, the issuer patterns, production.
- The gate `G1` "First mount" is a manual test: someone who did not write the quickstart follows
  only the page on a clean machine; the observed time and every point they stopped is recorded in
  the release checklist (`docs/release-checklist.md`, section 10). Over 15 minutes, or any step that
  needed outside help, fails the gate and the page is fixed.

### 4. The demo GIF

**Content (30 seconds).** Two terminals side by side, each a container with its own mount:

1. Agent A (role `finance`) and agent B (role `support`) mount the same folder (`/`) with
   different tokens. `ls /workspace/fs` in A shows `finance/`, `support/`, `AGENTS.md`; in B it
   shows `support/`, `AGENTS.md` (the `finance` folder is not visible, and a direct
   `cat finance/q3.md` fails with "No such file or directory", not "Permission denied",
   which leaks nothing: matches the server's behaviour for hidden paths, to be verified by
   the plan against `crates/agent-fs-server/src/store/`).
2. Each agent starts in its folder; a stand-in agent script prints the `AGENTS.md` it picks up
   (`/finance/AGENTS.md` for A, `/support/AGENTS.md` for B).
3. Each writes a file (`echo ... > notes.md`).
4. `agent-fs history /` shows both changes with the acting agent named (needs `A1`'s `act` claim:
   `act` is shown next to the principal, so the two agents are distinct even if they share one `sub`).

**Reproducible, in the repo:**

```
docs/demo/
  docker-compose.yaml   # throwaway project agent-fs-demo: server, two mount sidecars, two workloads
  seed.sh               # creates the folders, the two AGENTS.md files, the ACL for finance, mints two tokens with `act`
  agent.sh              # the stand-in agent: walks up from $PWD, prints the first AGENTS.md it finds
  demo.tape             # a `vhs` script (charmbracelet/vhs): the keystrokes, the timing, a split via tmux
  README.md             # how to re-record; the pinned vhs version
```

- The stand-in agent is a 10-line shell script so the recording is deterministic and needs no API
  key. The README of the demo says so. The Claude Code example (section 5) is the real version.
- The compose project follows Docker hygiene (own project, `down -v`) and never mounts on the host.
- `vhs` runs in a container (`ghcr.io/charmbracelet/vhs`, pinned by digest) driving `docker compose
  exec`. The output `docs/assets/demo.gif` is committed (target under 2 MB: 800 px wide, 12 fps,
  limited palette; plus `demo.mp4` for the docs site). Re-recording is a manual step, not CI, but
  CI runs `docs/demo/seed.sh` plus the assertions of the tape in a plain script
  (`docs/demo/check.sh`) so the demo cannot silently rot: A's listing contains `finance`, B's does
  not, history names both agents.

### 5. Examples (`examples/`)

Each example is a folder with a `README.md`, a compose file (own project name) and a `check.sh`
CI runs against it where it needs no secret.

| Example | Audience | What it shows | Notes |
|---|---|---|---|
| `examples/claude-code/` | Claude Code users | A mounted folder holding a `CLAUDE.md` (and the `AGENTS.md` it imports) so Claude Code, started in the folder, picks up the team's instructions; two agent identities with different folder access. | The README shows the commands. CI checks the mount and the files; it does not run Claude Code (needs an API key and is not deterministic). |
| `examples/platform/` | Platform builders (a paperclip-style multi-agent platform) | A small **token issuer service** (about 60 lines of Python or Node: one endpoint exchanging a platform credential for a short-lived JWT, one JWKS endpoint) in front of the server; each agent's sandbox is a workload plus a mount sidecar holding the token. This is issuer pattern A (section 7) as running code. | Replaces `docs/ventos-integration.md`. CI runs it end to end: issuer up, token fetched, mount, read, `history`. |
| `examples/okf-bundle/` | Knowledge teams | An Open Knowledge Format bundle (markdown files with YAML frontmatter, produced and validated with the repository's OKF skill) loaded into a folder, mounted, and searched with `grep`, `glob` and `ls`; an `AGENTS.md` at the bundle root that tells an agent how to navigate it. | The bundle is a small sample (a fake company, tens of files) committed in the example. The README states that the server has no semantic search by design (roadmap decision), so retrieval is `grep` and `glob` over the frontmatter text. |

Examples use the release images (`ghcr.io/<owner>/agent-fs-server`, `-mount`) by tag in their
compose files so they work for readers; in CI they are overridden to the locally built images.

### 6. The docs site (GitHub Pages)

- **Tool:** mdBook (a Rust tool, one binary, no Node toolchain, matches the repository's
  language). Source in `docs/site/` (`book.toml`, `src/SUMMARY.md`, pages). The existing
  `docs/specs`, `docs/plans` and `docs/benchmarks` stay outside the site source; the site links
  to the benchmark reports and to the specs on GitHub and does not render the plans.
- **Pages:**

  | Page | From |
  |---|---|
  | Introduction (why, the headline, the demo) | new |
  | Quickstart (Linux), Quickstart (macOS) | section 3 |
  | Concepts (tenants, paths, folders, links, ACLs, versions, history) | README "Concepts" |
  | The mount (Linux FUSE, macOS NFS, status folder, settings, limitations) | README mount sections |
  | Deploying the mount (Docker sidecar, Kubernetes) | README sidecar and Kubernetes |
  | CLI reference | generated: `scripts/gen-cli-docs.sh` runs `agent-fs --help` and each subcommand's `--help` into markdown, CI fails if the committed pages differ (the docs cannot drift from the flags) |
  | API reference | generated: the server exposes its OpenAPI document (`openapi.rs`); CI writes it to `docs/site/src/openapi.json` and the page embeds a static Redoc or Swagger-UI bundle (vendored, no CDN) |
  | Auth and issuer patterns | section 7 |
  | Configuration | README "Configuration" and `agent-fs.example.toml` |
  | Operating a server (roles, S3, Postgres settings, jobs, metrics) | README "Production setup" and `B1` |
  | Security model | section 8 |
  | Telemetry | section 9 |
  | Performance and benchmarks | links to `docs/benchmarks/` and a how-to-run page (`B1`) |
  | Contributing | `CONTRIBUTING.md` |

- **Deploy:** `.github/workflows/docs.yml`: on push to `main` that touches `docs/site/**`, the OpenAPI
  generator or the CLI source, build with a pinned mdBook version, run the link checker
  (`mdbook-linkcheck` or `lychee`) and the quickstart block test, and publish through
  `actions/deploy-pages` (permissions `pages: write`, `id-token: write`). On pull requests the same
  job builds and checks without deploying.
- **Domain:** a `CNAME` file when the domain is decided (`R1` open question: name and domains).
  Until then the project's `github.io` address.
- **Version banner:** the site tracks `main`; a banner names the latest release. A page that
  describes unreleased behaviour is not allowed on `main` of the site source (the PR that
  changes behaviour changes the page in the same PR, as for the mount docs today).

### 7. Issuer patterns

The server stores no users: it trusts JWTs from configured issuers (`[[auth.issuers]]` with
`jwks_url` or `public_key_file`, `agent-fs.example.toml`, README "Authentication"). The site page
"Issuer patterns" documents the two ways to be that issuer. Identity stays neutral: `sub` means
what the issuer says; `act` (item `A1`) names the acting agent for audit and history only and
never grants access.

| | Pattern A: a platform issues tokens | Pattern B: a small team issues its own tokens |
|---|---|---|
| Who | A product that already knows its users, orgs and agents (a multi-agent platform). | A team or a single operator with a handful of agents. |
| Keys | The platform's backend holds the signing key and publishes a JWKS. The server config has `jwks_url`. | An operator-generated key pair (`agent-fs-server keys generate`, `P1`). The server config has `public_key_file`. |
| Minting | The backend mints a short-lived token per agent sandbox: `tenant` from the org, `sub` from the user or agent, `groups`, `scope`, optional `paths` and `act`. The sandbox's sidecar fetches it (token exchange) and re-fetches at about 80% of its lifetime and after a 401. | The operator runs `agent-fs-server token mint ...` (or a short script) and writes the token to a file the mount reads (`--token-file`). Rotation is the operator's job (a cron job or CI step). |
| Trust boundary | The sandbox holds no token and no key; the sidecar holds only the short-lived token. | Same, with a longer-lived token; the key never leaves the operator's host. |
| Example | `examples/platform/` | the quickstart |
| Production fit | Yes. | Small deployments; documented limits: no per-agent revocation other than expiry, so keep lifetimes short. |

The page states the rules both follow: a token names exactly one tenant; `paths` narrows a token
to prefixes; scopes are `fs:read`, `fs:write`, `fs:admin`; allowed algorithms are EdDSA, ES256,
RS256; HS256 is off by default; unknown key ids trigger a JWKS refetch (README "Authentication"
text, moved). It documents the exchange sequence of the existing `docs/ventos-integration.md` in
platform-neutral words (the diagram stays; names such as "Ventos backend" become "platform
backend").

### 8. The security model document

`docs/site/src/security-model.md`, linked from `SECURITY.md` and the README. Contents, each
grounded in existing behaviour (the plan checks each statement against code and tests, and removes
any it cannot):

- **Assets and actors:** tenants' files and metadata; the server operator; token issuers; agents
  (sandboxed, untrusted); human users.
- **Boundaries:**
  - *Tenant isolation*: every table row carries `tenant_id`; Postgres row-level security
    (`agent_fs_current_tenant()` policies, `migrations/0001_init.sql`) holds when the server's role is
    not the table owner and not `BYPASSRLS` (the server logs a warning at startup when it is).
  - *Per-path ACLs*: carriers and entries, checked on every request; hidden paths are not
    disclosed by errors.
  - *Tokens*: signature, issuer, audience, expiry; scope and `paths` limits; `act` is attribution
    only.
  - *The mount*: the sandbox has no token and no privileges; the sidecar holds the token and needs
    `SYS_ADMIN` and `/dev/fuse` (Linux) or a loopback NFS listener (macOS). One mount, one actor.
  - *Open mode* (`auth.mode = "none"`) is for local use only.
- **Audit:** every change is recorded with principal and, when present, the acting agent; the
  log is append-only from the application's view (state what the database roles allow).
- **Data at rest and in transit:** blobs in S3 (the operator's bucket policy and encryption),
  Postgres (the operator's disk encryption); TLS terminates at the operator's proxy; the metrics
  port (9464) is unauthenticated and must not be exposed.
- **Not protected against:** a malicious server operator or database owner; a compromised issuer
  key; a compromised sidecar (it has the token); a host admin with access to the mount namespace.
  No bring-your-own-key in the core (paid edition, roadmap).
- **Supply chain:** release checksums and provenance attestations (`P1`), `cargo deny` in CI.
- **Reporting:** `SECURITY.md`.

The review gate "Isolation" of `G1` (every new endpoint and claim reviewed) produces the checklist
this page ends with; the page links the test names that enforce each boundary.

### 9. The telemetry section

Telemetry is item `T1`; this spec places the text, `T1` fixes the facts. Server: an anonymous ping
at first start and a weekly heartbeat with range-bucketed counts. CLI: a ping at first run. Mount:
none. On by default, documented, easy to turn off.

Deliverables for `D1`:

- `docs/site/src/telemetry.md`: exactly what is sent (the field list and example payload, copied
  from the `T1` spec and checked against the code by a test that prints the payload), what is never
  sent (no paths, file names, tokens, tenant ids, IP-derived data stored), where it goes, how to turn
  it off (config key and environment variable, named in `T1`), and how the mount differs.
- README: one sentence under "Status" and one in the quickstart ("The server and CLI send anonymous
  usage counts; see Telemetry to turn them off"), so nobody is surprised. The quickstart text shows
  the opt-out command.
- A line in `NOTICE`'s or the docs' privacy statement is not required; the page is the statement.

### 10. Release checklist (`docs/release-checklist.md`)

A short checklist the owner runs before tagging, owning the gate evidence that is not
automated: `G1` measurements pasted (`B1` report link), the isolation review done, an attribution
check (a change by an `act` token shows the agent in `history`), the first-mount trial (tester name,
time, notes), `CHANGELOG.md` section, docs site built from the tag, `SECURITY.md` and Discussions
enabled, branch protection with the DCO and CI checks required.

## Testing

| Test | Proves |
|---|---|
| `scripts/run-quickstart.sh` in CI (docs workflow) | The quickstart's tagged blocks run and end with the file readable through the mount |
| `docs/demo/check.sh` in CI | A sees `finance`, B does not, `history` names both agents; the demo cannot rot |
| `examples/*/check.sh` in CI | Each example starts and its stated result holds (the Claude Code example checks the mount and files only) |
| `scripts/check-dco.sh` with fixture repositories (signed, unsigned, wrong email, merge commit) | The DCO check passes and fails as specified |
| `cargo deny check` | No disallowed licence among dependencies, no known-vulnerable crate |
| CLI-docs generator diff check | The site's CLI reference matches the binary's `--help` |
| Link checker on README, site and `SECURITY.md` | No dead pointers after the README split |
| Telemetry payload test (from `T1`) vs `telemetry.md` | The documented fields equal the sent fields |
| The "First mount" trial (manual, gate `G1`) | Under 15 minutes, no outside help |

## Rollout and compatibility

Three PRs, in this order:

1. **Legal and community** (no dependencies): `LICENSE`, `NOTICE`, `DCO`, `CONTRIBUTING.md`,
   `SECURITY.md`, `CODE_OF_CONDUCT.md`, issue templates, `CODEOWNERS`, `deny.toml`, the DCO
   workflow, `license` in the manifests, the `CLAUDE.md` Git rule. Lands before `P1`.
2. **Docs site and README**: the site skeleton, moved pages, generators, the README rewrite,
   `docs.yml`, the security model, issuer patterns, telemetry page, the removal of
   `docs/ventos-integration.md`. Needs `A1`, `T1` and `P1` for the facts it states.
3. **Demo, examples, quickstart test:** needs `MT5` and `A1`; produces the GIF.

The repository settings (Discussions, private vulnerability reporting, Pages source,
branch protection, required checks) are the owner's switches; the PR descriptions list them.
The launch sequence starts after `G1`; this spec does not schedule it.

The README split removes content from the front page, not from the project: nothing is deleted
without a destination in the table of section 1. The old README stays in git history.

## Open questions

1. **Docs tool.** mdBook (recommended: Rust, one binary, no Node) versus MkDocs Material (nicer
   search and theming, needs Python). Recommended: mdBook for v0.1; revisit if search matters.
2. **DCO and agent-written commits.** The owner signs off on commits an agent prepares
   (`git commit -s` with the owner's identity). Recommended: yes, and `CLAUDE.md` says so. A
   `Signed-off-by` in an agent's own name is never written.
3. **macOS first-mount timing.** The gate's 15 minutes is measured on the Linux path by the tester.
   Recommended: the owner also times the macOS page once, on a real Mac, and records it in the
   checklist; CI cannot.
4. **Code of conduct.** Not on the owner's list. Recommended: add the Contributor Covenant.
5. **Where the example token issuer lives.** In `examples/platform/` as shown (recommended) versus
   a published helper image. Recommended: example only, to keep identity neutral in the core.
6. **`docs/ventos-integration.md`.** Recommended: replace by the generic platform example and
   remove the file; keep the Ventos name out of public docs unless the owner wants the reference.
