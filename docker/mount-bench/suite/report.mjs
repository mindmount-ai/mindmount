// The run's results and report.
//   node report.mjs header                    prints the header JSON, from the HEADER_* variables
//                                             run.sh sets and this machine's CPUs and RAM
//   node report.mjs build HEADER STEPS OUTDIR writes OUTDIR/results.json and OUTDIR/report.md,
//                                             prints the report, and exits 1 when an expected
//                                             step is missing, failed or was skipped
// No gate on times, ratios or requests. The one verdict is the large group's bytes table: its Gate
// column says whether a step sent more than its limit; it never changes the exit code.
import os from "node:os";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { REAL_S3, REPORTED_ONLY_STEPS, STEPS } from "./steps.mjs";

const LOCAL_PASSES = 3;
const BYTES_PER_GB = 2 ** 30;
const INLINE_LIMIT_TEXT = "256 KiB";
// run-suite.sh's settle wait, for the note on counts that did not settle.
const SETTLE_MAX_SECONDS = 10;
// The flags of every npm call in run-suite.sh.
const NPM_FLAGS = ["--offline", "--no-audit", "--no-fund", "--ignore-scripts", "--no-bin-links", "--loglevel=error", "--cache /npm-cache"];
const METHOD = [
  "local: median of 3, measured once per run; mount: one run per profile",
  "cold grep: an empty mount (kernel and content cache; Postgres still holds the notes in memory) on the mount side, a dropped page cache on the local side",
];
const COLD_GREP = "cold grep -r";
const RATIO_ONE_DECIMAL_BELOW = 10;
// Ratios round up, so a ratio never shows lower than it is; the epsilon keeps 2.0 at 2.0.
const ROUNDING_EPSILON = 1e-9;
const SUB_SECOND_DECIMALS = 3;
const SECONDS_DECIMALS = 1;
const NO_VALUE = "-";
const LARGE_GROUP = "large";
const KIB = 1024;
const MIB = 2 ** 20;
// The bytes gate: a step may send 2 x the changed bytes, plus this much per save for requests,
// headers and the metadata around each save.
const SENT_PER_SAVE_BYTES = 64 * KIB;
const SENT_PER_CHANGED_BYTE = 2;
// An open is one metadata lookup, a few KiB with headers; more means it downloaded content.
export const OPEN_RX_MAX_BYTES = 64 * KIB;
// A mount step whose counts settled this much later than the step ended did work after its sync.
const WORK_AFTER_SYNC_SECONDS = 0.5;
const WORK_AFTER_SYNC_MARK = " (work after the sync)";

// --- the header -------------------------------------------------------------------------------

const REQUIRED_HEADER_VARIABLES = [
  "HEADER_COMMIT",
  "HEADER_DIRTY",
  "HEADER_STARTED_UTC",
  "HEADER_SMOKE",
  "HEADER_GROUPS",
  "HEADER_SQLITE_COMMITS",
  "HEADER_S3_STORAGE",
  "HEADER_VERSIONED",
  "HEADER_HISTORY_WINDOW_DAYS",
  "HEADER_PROFILES",
  "HEADER_INSTANCE_TYPE",
  "HEADER_OS",
  "HEADER_POSTGRES",
  "HEADER_DATABASE_ROLE",
  "HEADER_JOBS",
  "HEADER_TOXICS",
  "HEADER_FIXTURES",
  "HEADER_MOUNT_CONFIG",
];

const nonEmptyLines = (text) => text.split("\n").filter((line) => line.trim() !== "");

// HEADER_POSTGRES holds one "setting<TAB>value" line per setting, as Postgres's SHOW reports it.
// HEADER_S3_BUCKET, _REGION and _PREFIX are set only when the real-S3 run ran; HEADER_CPU_MODEL
// may be empty.
export function buildHeader(env, osInfo = os) {
  const missing = REQUIRED_HEADER_VARIABLES.filter((name) => env[name] === undefined);
  if (missing.length) throw new Error(`missing header variables: ${missing.join(", ")}`);
  const cpus = osInfo.cpus();
  const realS3 = env.HEADER_S3_BUCKET
    ? { bucket: env.HEADER_S3_BUCKET, region: env.HEADER_S3_REGION, prefix: env.HEADER_S3_PREFIX }
    : "not run";
  return {
    commit: env.HEADER_COMMIT,
    dirty: env.HEADER_DIRTY === "true",
    started_utc: env.HEADER_STARTED_UTC,
    smoke: env.HEADER_SMOKE === "true",
    groups: env.HEADER_GROUPS.split(",").filter((name) => name !== ""),
    sqlite_commits: Number(env.HEADER_SQLITE_COMMITS),
    versioned: env.HEADER_VERSIONED === "true",
    history_window_days: Number(env.HEADER_HISTORY_WINDOW_DAYS),
    profiles_measured: env.HEADER_PROFILES.split(",").filter((name) => name !== ""),
    machine: {
      instance_type: env.HEADER_INSTANCE_TYPE,
      // lscpu on the host names ARM cores, which node reports as "unknown".
      cpu_model: env.HEADER_CPU_MODEL || cpus[0]?.model?.trim() || null,
      vcpus: cpus.length,
      ram_gb: Math.round((osInfo.totalmem() / BYTES_PER_GB) * 10) / 10,
    },
    os: env.HEADER_OS,
    kernel: osInfo.release(),
    postgres: Object.fromEntries(
      nonEmptyLines(env.HEADER_POSTGRES).map((line) => {
        const tab = line.indexOf("\t");
        return [line.slice(0, tab), line.slice(tab + 1)];
      }),
    ),
    database_role: env.HEADER_DATABASE_ROLE,
    jobs: env.HEADER_JOBS,
    toxics: JSON.parse(env.HEADER_TOXICS),
    s3: { profiles: `rustfs, objects on ${env.HEADER_S3_STORAGE}`, real_s3: realS3 },
    fixtures: JSON.parse(env.HEADER_FIXTURES),
    npm_flags: NPM_FLAGS,
    mount_config: nonEmptyLines(env.HEADER_MOUNT_CONFIG),
    method: METHOD,
  };
}

// --- results ------------------------------------------------------------------------------------

export function parseStepLog(text) {
  return nonEmptyLines(text).map((line, index) => {
    try {
      return JSON.parse(line);
    } catch (error) {
      throw new Error(`steps.jsonl line ${index + 1} is not valid JSON: ${error.message}`);
    }
  });
}

function median(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}

const ranOk = (line) => line && !line.skipped && line.exit_code === 0;

// The profiles the run was expected to measure, as run.sh recorded them (a run may measure one).
const expectedProfiles = (header) => header.profiles_measured;

function localEntry(steps, group, step) {
  const passes = Array.from({ length: LOCAL_PASSES }, (_, index) =>
    steps.find((s) => s.place === "local" && s.pass === index + 1 && s.group === group && s.step === step),
  );
  const failed = passes.find((line) => line && !line.skipped && line.exit_code !== 0);
  const complete = passes.every(ranOk);
  const entry = {
    group,
    step,
    seconds: passes.map((line) => (line && !line.skipped ? line.seconds : null)),
    median: complete ? median(passes.map((line) => line.seconds)) : null,
    // The first non-zero exit; null when no pass failed but one was skipped or is missing.
    exit_code: failed ? failed.exit_code : complete ? 0 : null,
    skipped: passes.some((line) => line?.skipped === true),
  };
  if (passes.some((line) => line && "caches_dropped" in line)) entry.caches_dropped = passes.map((line) => line?.caches_dropped ?? null);
  return entry;
}

// The large group's step-log fields; the other groups have none.
const BYTE_FIELDS = [
  "tx_bytes", "rx_bytes", "open_rx_bytes", "changed_bytes", "saves", "file_bytes", "commits", "channel_seconds",
  "object_uploaded_bytes", "object_copied_bytes", "object_requests", "manifest_bytes",
  "copy_requests", "reads", "read_ms_median", "read_ms_p99", "object_deletes_rows",
  "range_requests", "manifest_requests", "get_requests", "cache_bytes_before",
];

function profileEntry(steps, profile, group, step) {
  const line = steps.find((s) => s.place === "mount" && s.profile === profile && s.group === group && s.step === step);
  return {
    group,
    step,
    seconds: line?.seconds ?? null,
    settled_seconds: line?.settled_seconds ?? null,
    exit_code: line?.exit_code ?? null,
    skipped: line?.skipped === true,
    settled: line?.settled ?? null,
    routes: line?.routes ?? {},
    missing: !line,
    feed: line?.feed ?? null,
    ...(line && BYTE_FIELDS.some((field) => field in line) ? Object.fromEntries(BYTE_FIELDS.map((field) => [field, line[field] ?? null])) : {}),
  };
}

const everyStep = (header) => header.groups.flatMap((group) => STEPS[group].map((step) => [group, step]));

// `storage`, by profile: what run.sh recorded after the large group (readStorage); none for a
// run without the large group.
export function buildResults(header, steps, storage = {}) {
  return {
    header,
    local: everyStep(header).map(([group, step]) => localEntry(steps, group, step)),
    profiles: Object.fromEntries(
      expectedProfiles(header).map((profile) => [profile, everyStep(header).map(([group, step]) => profileEntry(steps, profile, group, step))]),
    ),
    ...(Object.keys(storage).length ? { storage } : {}),
  };
}

// --- after the large group: run.sh's storage files ---------------------------------------------

const CHECK_TIMES = ["before-release", "after-release"];

const readJson = (path) => (existsSync(path) ? JSON.parse(readFileSync(path, "utf8")) : null);

// One `chunks check`: its exit status (null when it did not run), its summary line (the last
// JSON line) and its findings (the lines before it).
function readCheck(outDir, profile, when) {
  const base = join(outDir, `chunks-check-${profile}-${when}`);
  if (!existsSync(`${base}.exit`)) return { exit: null, summary: null, findings: 0 };
  const lines = existsSync(`${base}.jsonl`) ? nonEmptyLines(readFileSync(`${base}.jsonl`, "utf8")) : [];
  let summary = null;
  try {
    summary = lines.length ? JSON.parse(lines.at(-1)) : null;
  } catch {
    summary = null;
  }
  return { exit: Number(readFileSync(`${base}.exit`, "utf8").trim()), summary, findings: Math.max(lines.length - 1, 0) };
}

// The large group's storage files of each profile, or nothing when the group did not run.
export function readStorage(header, outDir) {
  if (!header.groups.includes(LARGE_GROUP)) return {};
  return Object.fromEntries(
    expectedProfiles(header).map((profile) => {
      const before = readJson(join(outDir, `release-${profile}-before.json`));
      const after = readJson(join(outDir, `release-${profile}-after.json`));
      const release = readJson(join(outDir, `release-${profile}.json`));
      const deletes = before?.requests && after?.requests ? (after.requests.delete ?? 0) - (before.requests.delete ?? 0) : null;
      return [
        profile,
        {
          postgres: readJson(join(outDir, `storage-${profile}.json`)),
          release: release && { ...release, object_delete_requests: deletes },
          checks: Object.fromEntries(CHECK_TIMES.map((when) => [when, readCheck(outDir, profile, when)])),
        },
      ];
    }),
  );
}

// Every expected step that is missing, failed or was skipped, one line each.
export function incompleteSteps(results) {
  const problems = [];
  for (const entry of results.local) {
    if (entry.median === null) problems.push(`local disk / ${entry.group} / ${entry.step}: ${localStatus(entry)}`);
  }
  for (const [profile, entries] of Object.entries(results.profiles)) {
    for (const entry of entries) {
      if (!ranOk(entry)) problems.push(`${profile} / ${entry.group} / ${entry.step}: ${mountStatus(entry)}`);
    }
  }
  for (const [profile, storage] of Object.entries(results.storage ?? {})) {
    for (const [when, check] of Object.entries(storage.checks)) {
      if (check.exit !== 0) problems.push(`${profile} / chunks check ${when}: ${checkStatus(check)}`);
    }
  }
  return problems;
}

// --- formatting ---------------------------------------------------------------------------------

const formatCount = (count) => count.toLocaleString("en-US");
const formatSeconds = (seconds) => `${seconds.toFixed(seconds < 1 ? SUB_SECOND_DECIMALS : SECONDS_DECIMALS)} s`;

function formatRatio(local, mount) {
  if (local === 0) return mount === 0 ? "1.0×" : "∞";
  const ratio = mount / local;
  if (ratio >= RATIO_ONE_DECIMAL_BELOW) return `${formatCount(Math.ceil(ratio - ROUNDING_EPSILON))}×`;
  return `${(Math.ceil(ratio * 10 - ROUNDING_EPSILON) / 10).toFixed(1)}×`;
}

function localStatus(entry) {
  if (entry.median !== null) return formatSeconds(entry.median);
  if (entry.exit_code !== null) return `failed (exit ${entry.exit_code})`;
  return entry.skipped ? "skipped" : "missing";
}

function mountStatus(entry) {
  if (entry.missing) return "missing";
  if (entry.skipped) return "skipped";
  if (entry.exit_code !== 0) return `failed (exit ${entry.exit_code})`;
  return formatSeconds(entry.seconds);
}

const routeTotals = (routes) =>
  Object.values(routes).reduce((sum, route) => ({ count: sum.count + route.count, seconds: sum.seconds + route.seconds }), { count: 0, seconds: 0 });

export function formatBytes(bytes) {
  if (bytes >= MIB * KIB) return `${(bytes / (MIB * KIB)).toFixed(2)} GiB`;
  if (bytes >= MIB) return `${(bytes / MIB).toFixed(1)} MiB`;
  if (bytes >= KIB) return `${(bytes / KIB).toFixed(1)} KiB`;
  return `${formatCount(Math.round(bytes))} B`;
}

// What a step may send, and whether it stayed within it and its open stayed a metadata lookup.
export function bytesGate(entry) {
  const limit = SENT_PER_CHANGED_BYTE * entry.changed_bytes + SENT_PER_SAVE_BYTES * entry.saves;
  const openOk = entry.open_rx_bytes === null || entry.open_rx_bytes <= OPEN_RX_MAX_BYTES;
  return { limit, pass: entry.tx_bytes <= limit && openOk };
}

const measuredLarge = (entry) => entry.group === LARGE_GROUP && ranOk(entry) && typeof entry.tx_bytes === "number";

// The large group's gated steps of a profile that ran and have their byte counts.
export const largeEntries = (entries) => entries.filter((entry) => measuredLarge(entry) && !REPORTED_ONLY_STEPS.includes(entry.step));

// The large group's reported-only steps (reads, the copy, the long-history SQLite run) that ran
// and have their byte counts.
export const reportedOnlyEntries = (entries) => entries.filter((entry) => measuredLarge(entry) && REPORTED_ONLY_STEPS.includes(entry.step));

const OBJECT_OPS = ["put", "get", "delete"];

// "put 3, get 0, delete 0", each divided by `per` (1 decimal when it is not whole); "-" for a run
// without the counters.
function formatObjectRequests(requests, per = 1) {
  if (!requests || per <= 0) return NO_VALUE;
  const value = (count) => (Number.isInteger(count / per) ? formatCount(count / per) : (count / per).toFixed(1));
  return OBJECT_OPS.map((op) => `${op} ${value(requests[op] ?? 0)}`).join(", ");
}

const formatManifest = (entry) => (typeof entry.manifest_bytes === "number" ? formatBytes(entry.manifest_bytes) : NO_VALUE);

function formatObjectWritten(entry) {
  const hasObjectBytes = typeof entry.object_uploaded_bytes === "number" && typeof entry.object_copied_bytes === "number";
  return hasObjectBytes ? `${formatBytes(entry.object_uploaded_bytes)} + ${formatBytes(entry.object_copied_bytes)}` : NO_VALUE;
}

// One row per large step. Per-save columns divide by the step's saves, so a run of 3 SQLite
// commits and a run of 100 compare; the step's time already leaves out the waits for the byte counters. A SQLite step also shows
// its per-commit figures, so runs with different commit counts compare.
function bytesTable(entries) {
  const lines = [
    `Bytes the mount sent on its network interface, against its limit (${SENT_PER_CHANGED_BYTE} × changed + ${SENT_PER_SAVE_BYTES / KIB} KiB × saves), and what a full upload of the file sends per save:`,
    "",
    "| Step | Sent | Changed | Saves | Limit | Gate | Open received | Full upload per save | Per save: time, bytes | Per commit: time, bytes | Object storage written (uploaded + copied) | Object requests per save | Manifest of the saved version |",
    "|---|---|---|---|---|---|---|---|---|---|---|---|---|",
  ];
  for (const entry of largeEntries(entries)) {
    const { limit, pass } = bytesGate(entry);
    const open = entry.open_rx_bytes === null ? NO_VALUE : formatBytes(entry.open_rx_bytes);
    const perSave = entry.saves > 0 ? `${formatSeconds(entry.seconds / entry.saves)}, ${formatBytes(entry.tx_bytes / entry.saves)}` : NO_VALUE;
    const perCommit = entry.commits ? `${formatSeconds(entry.seconds / entry.commits)}, ${formatBytes(entry.tx_bytes / entry.commits)}` : NO_VALUE;
    lines.push(
      `| \`${entry.step}\` | ${formatBytes(entry.tx_bytes)} | ${formatBytes(entry.changed_bytes)} | ${formatCount(entry.saves)} | ${formatBytes(limit)} | ${pass ? "pass" : "miss"} | ${open} | ${formatBytes(entry.file_bytes)} | ${perSave} | ${perCommit} | ${formatObjectWritten(entry)} | ${formatObjectRequests(entry.object_requests, entry.saves)} | ${formatManifest(entry)} |`,
    );
  }
  lines.push(
    "",
    "Object requests are the server's requests to object storage over the step (`mindmount_object_requests_total`), per save. " +
      "The manifest is the saved version's, as `GET ?manifest` answers it after the step: the manifest a save's answer carries (`-`: the file was missing, a 404, or the step has no manifest value; an inline file answers 200 with an empty manifest, so its byte size shows).",
  );
  return lines;
}

// The re-read step's received bytes against the file and the commit's chunk; the copy's
// requests; the cold reads' latencies; the long-history run's delete queue.
function reportedOnlyDetail(entry) {
  if (entry.copy_requests !== undefined && entry.copy_requests !== null) return `copy requests: ${formatCount(entry.copy_requests)}`;
  if (typeof entry.reads === "number") {
    const p99 = entry.read_ms_p99 === null ? `${NO_VALUE} (too few reads for a p99)` : `${formatMs(entry.read_ms_p99)} ms`;
    return `${formatCount(entry.reads)} reads; per read: median ${formatMs(entry.read_ms_median)} ms, p99 ${p99}, received ${formatBytes(entry.rx_bytes / entry.reads)}`;
  }
  if (entry.commits) {
    const samples = entry.object_deletes_rows;
    const queue = samples ? `; \`object_deletes\` rows by commit: ${samples.map(({ commits, rows }) => `${commits}: ${formatCount(rows)}`).join(", ")}` : "";
    return `per commit: ${formatSeconds(entry.seconds / entry.commits)}, ${formatBytes(entry.tx_bytes / entry.commits)} sent${queue}`;
  }
  const received = `received ${formatBytes(entry.rx_bytes)} of a ${formatBytes(entry.file_bytes)} file`;
  if (typeof entry.range_requests !== "number") return received;
  const cache = typeof entry.cache_bytes_before === "number" ? formatBytes(entry.cache_bytes_before) : NO_VALUE;
  const gets = entry.get_requests ? `, whole-file gets ${formatCount(entry.get_requests)}` : "";
  return `${received}; ranges ${formatCount(entry.range_requests)}, manifest ${formatCount(entry.manifest_requests)}${gets}; ` +
    `the cache held ${cache} before, all files together`;
}

function reportedOnlyTable(entries) {
  const lines = [
    "Reported only, never gated: reads after another writer's commit, a copy, cold reads and SQLite with a long history. " +
      "Received and sent are the mount's network bytes over the step (sent includes the TCP acknowledgements of what it receives).",
    "",
    "The two re-read steps: another writer commits one 4 KiB page as a delta `PATCH` through the API (what a second mount sends); " +
      "the benchmark's one mount is the second mount that re-reads. Ranges and manifest are that mount's requests during the re-read " +
      "(a large file's ranges are 1 MiB; the changed 4 MiB chunk is 4 ranges, more means ranges were evicted or not cached).",
    "",
    "| Step | Time | Received | Sent | Object storage written (uploaded + copied) | Object requests | Manifest | Detail |",
    "|---|---|---|---|---|---|---|---|",
  ];
  for (const entry of reportedOnlyEntries(entries)) {
    lines.push(
      `| \`${entry.step}\` | ${formatSeconds(entry.seconds)} | ${formatBytes(entry.rx_bytes)} | ${formatBytes(entry.tx_bytes)} | ${formatObjectWritten(entry)} | ${formatObjectRequests(entry.object_requests)} | ${formatManifest(entry)} | ${reportedOnlyDetail(entry)} |`,
    );
  }
  return lines;
}

function checkStatus(check) {
  if (check.exit === null) return "did not run";
  const summary = check.summary
    ? ` (${formatCount(check.summary.listed)} chunk objects listed, ${formatCount(check.summary.orphans)} orphans, ${formatCount(check.summary.missing)} missing)`
    : "";
  if (check.exit === 0) return `clean, exit 0${summary}`;
  return `${check.exit === 1 ? "FOUND" : "FAILED"}, exit ${check.exit}${summary}`;
}

// After the large group: Postgres's sizes and GIN pending lists, the delete queue, the delete
// worker's timing and the two checks.
export function storageSection(storage) {
  const lines = ["", "After the large group:", ""];
  const postgres = storage.postgres;
  if (postgres) {
    const sizes = Object.entries(postgres.sizes).map(([name, bytes]) => `\`${name}\` ${formatBytes(bytes)}`);
    lines.push(`- Postgres sizes (\`pg_relation_size\` summed over each partition tree): ${sizes.join(", ")}.`);
    const partitions = postgres.gin_partitions;
    const pendingPages = partitions.reduce((sum, index) => sum + index.pending_pages, 0);
    const pendingTuples = partitions.reduce((sum, index) => sum + index.pending_tuples, 0);
    const maxPages = partitions.reduce((max, index) => Math.max(max, index.pending_pages), 0);
    const fastupdateOff = partitions.filter((index) => index.reloptions.split(",").includes("fastupdate=off")).length;
    lines.push(
      `- GIN pending list (\`pgstatginindex\` of each of the ${formatCount(partitions.length)} partition indexes): ${formatCount(pendingPages)} pending pages ` +
        `(at most ${formatCount(maxPages)} in one), ${formatCount(pendingTuples)} pending tuples. ` +
        `\`fastupdate\` is off on ${formatCount(fastupdateOff)} of them, which keeps no pending list: entries go straight into the index.`,
    );
    lines.push(`- \`object_deletes\` rows: ${formatCount(postgres.object_deletes_rows)} (each waits out the delete grace of an hour).`);
  } else {
    lines.push("- Postgres sizes: not recorded.");
  }
  const release = storage.release;
  if (!release) {
    lines.push("- Delete worker: not timed.");
  } else if (release.rows_due === 0) {
    lines.push("- Delete worker: the queue was empty, nothing to time.");
  } else {
    const took = release.timed_out
      ? `timed out after ${formatSeconds(release.waited_seconds)}`
      : release.claim_seen
        ? `${formatSeconds(release.seconds)} from its first claim to its finish`
        : `claimed and settled between two reads ${release.poll_seconds} s apart`;
    const count = release.object_delete_requests;
    const deletes = count === null ? "" : `, ${formatCount(count)} object-storage delete ${count === 1 ? "request" : "requests"}`;
    lines.push(
      `- Delete worker, with all ${formatCount(release.rows_due)} queued rows made due at once: ${took}; ` +
        `${formatSeconds(release.waited_seconds)} including the wait for the job's turn; ${formatCount(release.rows_left)} rows left${deletes}.`,
    );
  }
  for (const [when, check] of Object.entries(storage.checks)) {
    lines.push(`- \`chunks check\` ${when.replace("-", " ")}: ${checkStatus(check)}.`);
  }
  return lines;
}

const NOT_SETTLED_MARK = " (not settled)";

// The history line of the report header, with the window the run set; compare prints it for both runs.
export const historyLine = (header) =>
  `- History: ${header.versioned ? `on (${header.history_window_days} days) for the tenant` : "off"}`;

function headerList(header) {
  const machine = header.machine;
  const fixtures = header.fixtures;
  const realS3 = header.s3.real_s3;
  const toxics = Object.entries(header.toxics).map(([profile, proxies]) => {
    const delays = Object.entries(proxies).flatMap(([proxy, list]) =>
      list.map((toxic) => `${proxy} ${toxic.latency} ms (${toxic.type}, ${toxic.stream})`),
    );
    return `${profile}: ${delays.length ? delays.join(", ") : "none"}`;
  });
  const tags = Object.entries(fixtures.git.refs).map(
    ([ref, facts]) => `tag ${ref} ${formatCount(facts.files)} files (${formatCount(facts.over_inline)} over the inline limit)`,
  );
  return [
    `- Commit: ${header.commit}${header.dirty ? " (with uncommitted changes)" : ""}`,
    `- Started: ${header.started_utc}`,
    `- Fixtures set: ${header.smoke ? "smoke" : "full"}`,
    `- Groups: ${header.groups.join(", ")}${header.groups.includes(LARGE_GROUP) ? ` (SQLite commits: ${header.sqlite_commits})` : ""}`,
    historyLine(header),
    `- Machine: ${machine.instance_type}, ${machine.cpu_model ?? "unknown CPU"}, ${machine.vcpus} vCPU, ${machine.ram_gb} GB RAM`,
    `- OS: ${header.os}, kernel ${header.kernel}`,
    `- Postgres: ${Object.entries(header.postgres).map(([key, value]) => `${key} = ${value}`).join(", ")}`,
    `- Database role: ${header.database_role}`,
    `- Background jobs: ${header.jobs}`,
    `- Toxics, as read back from toxiproxy: ${toxics.join("; ")}`,
    `- S3: the RustFS container in every benchmark profile (${header.s3.profiles}); ${
      typeof realS3 === "object" ? `real S3: bucket ${realS3.bucket}, region ${realS3.region}, prefix ${realS3.prefix}` : `real S3: ${realS3}`
    }`,
    `- Fixtures: npm ${formatCount(fixtures.npm.files)} files in node_modules (${formatCount(fixtures.npm.over_inline)} over the inline limit); ` +
      `git ${formatCount(fixtures.git.objects)} objects, ${tags.join(", ")}; notes ${formatCount(fixtures.notes.files)} files`,
    `- npm flags: \`${header.npm_flags.join(" ")}\``,
    `- Mount config: ${header.mount_config.map((line) => `\`${line}\``).join(", ")}`,
    ...header.method.map((sentence) => `- ${sentence}`),
  ];
}

function profileTable(results, profile) {
  const entries = results.profiles[profile];
  const title = profile === REAL_S3 ? "Real S3" : `Benchmark profile: ${profile}`;
  const lines = [
    `## ${title}`,
    "",
    "| Step | Local disk | Mount | Ratio | Requests | Server time, summed over requests |",
    "|---|---|---|---|---|---|",
  ];
  entries.forEach((entry, index) => {
    const local = results.local[index];
    const ratio = local.median !== null && ranOk(entry) ? formatRatio(local.median, entry.seconds) : NO_VALUE;
    const ran = !entry.missing && !entry.skipped;
    const totals = routeTotals(entry.routes);
    const requests = ran ? `${formatCount(totals.count)}${entry.settled === false ? NOT_SETTLED_MARK : ""}` : NO_VALUE;
    const serverTime = ran ? formatSeconds(totals.seconds) : NO_VALUE;
    lines.push(`| \`${entry.step}\` | ${localStatus(local)} | ${mountStatus(entry)}${workAfterSyncMark(entry)} | ${ratio} | ${requests} | ${serverTime} |`);
  });
  lines.push("", "Requests per route, by count (count, of which 404, and server time), and the time until the counts settled:", "");
  for (const entry of entries) lines.push(`- ${routeDetail(entry)}`);
  lines.push(...feedTable(entries));
  lines.push(...profileNotes(results, profile, entries));
  if (largeEntries(entries).length) lines.push("", ...bytesTable(entries));
  if (reportedOnlyEntries(entries).length) lines.push("", ...reportedOnlyTable(entries));
  if (results.storage?.[profile]) lines.push(...storageSection(results.storage[profile]));
  return [...lines, ""];
}

// --- the change feed ---------------------------------------------------------------------------

// The spec's goal, measured and not gated: in these steps at most this share of the requests are
// repeat requests in subscribed folders.
const REPEAT_GOAL_SHARE = 0.01;
const REPEAT_GOAL_STEPS = /^npm (ci|install)/;
const RATE_DECIMALS = 1;
const MS_DECIMALS = 2;
const SHARE_DECIMALS = 2;

const formatRate = (value) => (value === null || value === undefined ? NO_VALUE : value.toFixed(RATE_DECIMALS));
const formatMs = (value) => (value === null || value === undefined ? NO_VALUE : value.toFixed(MS_DECIMALS));
const MS_PER_SECOND = 1000;

// A check time in ms, or "> bound" when it fell past the histogram's top bound
// (`check_ms_*_above`): the histogram cannot tell how far past.
export function formatCheckMs(value, aboveMs) {
  if (aboveMs !== null && aboveMs !== undefined) {
    return aboveMs >= MS_PER_SECOND ? `> ${formatCount(aboveMs / MS_PER_SECOND)} s` : `> ${formatCount(aboveMs)} ms`;
  }
  return formatMs(value);
}

// The step's failed checks, "(12 timed out, 1 failed)"; empty when none failed.
export function formatFailedChecks(feed) {
  const timedOut = feed.failures?.timeout ?? 0;
  const failed = feed.failures?.error ?? 0;
  const parts = [];
  if (timedOut > 0) parts.push(`${formatCount(timedOut)} timed out`);
  if (failed > 0) parts.push(`${formatCount(failed)} failed`);
  return parts.length ? ` (${parts.join(", ")})` : "";
}

// The step's repeat requests in subscribed folders as a share of all its requests; null when the
// mount reported no counts.
export function repeatShare(entry) {
  const repeats = entry.feed?.mount?.repeats;
  if (repeats === undefined || repeats === null) return null;
  const total = routeTotals(entry.routes).count;
  return total > 0 ? repeats / total : 0;
}

const formatShare = (share) => (share === null ? NO_VALUE : `${(share * 100).toFixed(SHARE_DECIMALS)}%`);

// Per step: the mount's feed counters and the server's feed metrics over the step and its settle
// wait. A run without the feed (an older server or mount) has no table.
export function feedTable(entries) {
  const measured = entries.filter((entry) => ranOk(entry) && entry.feed);
  if (!measured.some((entry) => entry.feed.checks > 0 || entry.feed.mount)) return [];
  const lines = [
    "",
    "Change feed, per step (the server's numbers cover the step and its settle wait; the mount's are the status folder's counters):",
    "",
    "| Step | Folders subscribed | Answers trusted by feed | Repeat requests in subscribed folders | Share of requests | Frames/s | Checks/s (failed ones included) | Feed statements/s | Catch-ups/s | Rows read per check | ms per check, median / p99 (failed checks) | `relist` lines |",
    "|---|---|---|---|---|---|---|---|---|---|---|---|",
  ];
  for (const entry of measured) {
    const { feed } = entry;
    const mount = feed.mount;
    lines.push(
      `| \`${entry.step}\` | ${mount ? formatCount(mount.folders) : NO_VALUE} | ${mount ? formatCount(mount.trusted) : NO_VALUE} | ` +
        `${mount ? formatCount(mount.repeats) : NO_VALUE} | ${formatShare(repeatShare(entry))} | ${formatRate(feed.frames_per_second)} | ` +
        `${formatRate(feed.checks_per_second)} | ${formatRate(feed.statements_per_second)} | ${formatRate(feed.catch_ups_per_second)} | ` +
        `${formatRate(feed.rows_read_per_check)} | ${formatCheckMs(feed.check_ms_median, feed.check_ms_median_above)} / ` +
        `${formatCheckMs(feed.check_ms_p99, feed.check_ms_p99_above)}${formatFailedChecks(feed)} | ${formatCount(feed.lines.relist)} |`,
    );
  }
  const goal = measured
    .filter((entry) => REPEAT_GOAL_STEPS.test(entry.step) && repeatShare(entry) !== null)
    .map((entry) => `\`${entry.step}\` ${formatShare(repeatShare(entry))} (${repeatShare(entry) <= REPEAT_GOAL_SHARE ? "met" : "missed"})`);
  if (goal.length) {
    lines.push("", `Goal, measured and not gated: at most ${REPEAT_GOAL_SHARE * 100}% of the requests of \`npm ci\` and \`npm install\` are repeat requests in subscribed folders: ${goal.join("; ")}.`);
  }
  return lines;
}

function workAfterSyncMark(entry) {
  const late = ranOk(entry) && entry.settled && entry.settled_seconds - entry.seconds > WORK_AFTER_SYNC_SECONDS;
  return late ? WORK_AFTER_SYNC_MARK : "";
}

function routeDetail(entry) {
  const name = `\`${entry.step}\``;
  if (entry.missing || entry.skipped) return `${name}: ${mountStatus(entry)}`;
  const settled = entry.settled ? `settled after ${formatSeconds(entry.settled_seconds)}` : "counts not settled";
  const routes = Object.entries(entry.routes)
    .sort((a, b) => b[1].count - a[1].count)
    .map(([route, { count, not_found, seconds }]) => `\`${route}\` ${formatCount(count)} (${formatCount(not_found)} 404, ${formatSeconds(seconds)})`);
  return `${name}, ${settled}: ${routes.length ? routes.join("; ") : "no requests"}`;
}

function profileNotes(results, profile, entries) {
  const notes = [];
  const unsettled = entries.filter((entry) => entry.settled === false).map((entry) => `\`${entry.step}\``);
  if (unsettled.length) {
    notes.push(
      `Counts not settled: ${unsettled.join(", ")}. Requests still came in ${SETTLE_MAX_SECONDS} s after the step, or the server restarted during it; ` +
        "these counts may miss requests, which then count in the next step.",
    );
  }
  if (profile === REAL_S3) {
    const { npm, git } = results.header.fixtures;
    const tags = Object.entries(git.refs).map(([ref, facts]) => `${formatCount(facts.over_inline)} of ${formatCount(facts.files)} files in tag ${ref}`);
    notes.push(
      `Only files over the inline limit (${INLINE_LIMIT_TEXT}) reach S3: ${formatCount(npm.over_inline)} of ${formatCount(npm.files)} files in node_modules, ` +
        `${tags.join(" and ")} of the git repository, none in grep.`,
    );
  }
  return notes.flatMap((note) => ["", note]);
}

function warmColdGrepNote(results) {
  const coldGrep = results.local.find((entry) => entry.step === COLD_GREP);
  const warmPasses = (coldGrep?.caches_dropped ?? []).flatMap((dropped, index) => (dropped === false ? [index + 1] : []));
  if (!warmPasses.length) return [];
  return [
    `The local cold grep ran warm in pass ${warmPasses.join(", ")}: the page cache could not be dropped, so its ratios overstate the mount's slowdown.`,
    "",
  ];
}

export function renderReport(results) {
  const lines = [
    "# Mount benchmark",
    "",
    ...headerList(results.header),
    "",
    "Local disk is the median of the three local passes. Ratio is mount ÷ local disk, rounded up. " +
      "Server time stops when a handler returns, so it leaves out sending a streamed body (a large file's content).",
    "",
    "Each step ends with `sync` on a marker file, so a mount step ends when the server holds its work.",
    "",
    ...warmColdGrepNote(results),
  ];
  for (const profile of Object.keys(results.profiles)) lines.push(...profileTable(results, profile));
  return lines.join("\n");
}

// --- the command --------------------------------------------------------------------------------

function build(headerPath, stepsPath, outDir) {
  const header = JSON.parse(readFileSync(headerPath, "utf8"));
  const results = buildResults(header, parseStepLog(readFileSync(stepsPath, "utf8")), readStorage(header, outDir));
  const report = renderReport(results);
  writeFileSync(join(outDir, "results.json"), `${JSON.stringify(results, null, 2)}\n`);
  writeFileSync(join(outDir, "report.md"), report);
  process.stdout.write(report);
  const problems = incompleteSteps(results);
  if (problems.length) {
    console.error(`report.mjs: ${problems.length} expected step(s) or check(s) did not run and succeed:\n${problems.join("\n")}`);
    process.exitCode = 1;
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [command, ...args] = process.argv.slice(2);
  try {
    if (command === "header" && args.length === 0) {
      console.log(JSON.stringify(buildHeader(process.env), null, 2));
    } else if (command === "build" && args.length === 3) {
      build(...args);
    } else {
      console.error("usage: node report.mjs header | node report.mjs build HEADER STEPS OUTDIR");
      process.exitCode = 2;
    }
  } catch (error) {
    console.error(`report.mjs: ${error.message}`);
    process.exitCode = 1;
  }
}
