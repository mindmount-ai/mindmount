// Compares two benchmark runs.
//   node compare.mjs BEFORE/results.json AFTER/results.json
// Prints the header differences (when there are any), then one table per benchmark profile both
// runs have, with the real-S3 run when both have it, each step's requests per route and, when
// either run has them, the change feed's numbers. Exit 0; exit 2 for a missing or unreadable file.
// No gate: it shows times and ratios, never a verdict on them.
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { REAL_S3 } from "./steps.mjs";
import { bytesGate, formatBytes, formatCheckMs, historyLine, largeEntries, repeatShare } from "./report.mjs";

const USAGE_EXIT = 2;
// The commit, the dirty flag, the start time and the real-S3 prefix differ between any two runs.
const IGNORED_HEADER_PATHS = new Set(["commit", "dirty", "started_utc", "s3.real_s3.prefix"]);
const RATIO_ONE_DECIMAL_BELOW = 10;
const SUB_SECOND_DECIMALS = 3;
const SECONDS_DECIMALS = 1;
const NO_VALUE = "-";

const formatCount = (count) => count.toLocaleString("en-US");
const formatSeconds = (seconds) => `${seconds.toFixed(seconds < 1 ? SUB_SECOND_DECIMALS : SECONDS_DECIMALS)} s`;

function formatRatio(before, after) {
  if (before === 0) return after === 0 ? "1.00×" : "∞";
  const ratio = after / before;
  return `${ratio.toFixed(ratio < RATIO_ONE_DECIMAL_BELOW ? 2 : 0)}×`;
}

// A time, or why the step has none.
function status(entry) {
  if (!entry || entry.missing) return "missing";
  if (entry.skipped) return "skipped";
  if (entry.exit_code !== 0 || typeof entry.seconds !== "number") {
    return entry.exit_code === null || entry.exit_code === undefined ? "missing" : `failed (exit ${entry.exit_code})`;
  }
  return formatSeconds(entry.seconds);
}

const hasTime = (entry) => !!entry && !entry.missing && !entry.skipped && entry.exit_code === 0 && typeof entry.seconds === "number";

const totalRequests = (entry) =>
  entry && !entry.missing && !entry.skipped ? Object.values(entry.routes ?? {}).reduce((sum, route) => sum + route.count, 0) : null;

const formatRequests = (entry) => {
  const total = totalRequests(entry);
  return total === null ? NO_VALUE : formatCount(total);
};

// Dotted paths to leaf values; arrays count as one value.
function flatten(value, path = "", into = {}) {
  if (value !== null && typeof value === "object" && !Array.isArray(value)) {
    for (const [key, inner] of Object.entries(value)) flatten(inner, path ? `${path}.${key}` : key, into);
  } else {
    into[path] = value;
  }
  return into;
}

export function headerDifferences(before, after) {
  const left = flatten(before);
  const right = flatten(after);
  const paths = [...new Set([...Object.keys(left), ...Object.keys(right)])].filter((path) => !IGNORED_HEADER_PATHS.has(path));
  const show = (value) => (value === undefined ? "(absent)" : JSON.stringify(value));
  return paths
    .filter((path) => JSON.stringify(left[path]) !== JSON.stringify(right[path]))
    .map((path) => `- \`${path}\`: ${show(left[path])} → ${show(right[path])}`);
}

function profileTable(profile, beforeEntries, afterEntries) {
  const title = profile === REAL_S3 ? "Real S3" : `Benchmark profile: ${profile}`;
  const lines = [`## ${title}`, "", "| Step | Before | After | After ÷ before | Requests before → after |", "|---|---|---|---|---|"];
  const key = (entry) => `${entry.group}\t${entry.step}`;
  const afterByKey = new Map(afterEntries.map((entry) => [key(entry), entry]));
  for (const before of beforeEntries) {
    const after = afterByKey.get(key(before));
    const ratio = hasTime(before) && hasTime(after) ? formatRatio(before.seconds, after.seconds) : NO_VALUE;
    lines.push(`| \`${before.step}\` | ${status(before)} | ${status(after)} | ${ratio} | ${formatRequests(before)} → ${formatRequests(after)} |`);
  }
  return [...lines, ""];
}

// Each step's requests per route, before → after, routes by the after run's count.
function routesList(beforeEntries, afterEntries) {
  const key = (entry) => `${entry.group}\t${entry.step}`;
  const afterByKey = new Map(afterEntries.map((entry) => [key(entry), entry]));
  const lines = ["Requests per route, before → after:", ""];
  for (const before of beforeEntries) {
    const after = afterByKey.get(key(before));
    const routes = [...new Set([...Object.keys(before.routes ?? {}), ...Object.keys(after?.routes ?? {})])];
    const count = (entry, route) => entry?.routes?.[route]?.count ?? 0;
    routes.sort((a, b) => count(after, b) - count(after, a) || count(before, b) - count(before, a));
    const parts = routes.map((route) => `\`${route}\` ${formatCount(count(before, route))} → ${formatCount(count(after, route))}`);
    lines.push(`- \`${before.step}\`: ${parts.length ? parts.join("; ") : "no requests"}`);
  }
  return [...lines, ""];
}

// The change feed's numbers per step, before → after, when either run has them.
const FEED_COLUMNS = [
  ["Answers trusted by feed", (feed) => feed.mount?.trusted, 0],
  ["Repeat share", null, 2],
  ["Frames/s", (feed) => feed.frames_per_second, 1],
  ["Checks/s", (feed) => feed.checks_per_second, 1],
  ["Feed statements/s", (feed) => feed.statements_per_second, 1],
  ["Catch-ups/s", (feed) => feed.catch_ups_per_second, 1],
  ["Rows read per check", (feed) => feed.rows_read_per_check, 1],
  ["ms per check, median", (feed) => formatCheckMs(feed.check_ms_median, feed.check_ms_median_above), null],
  ["ms per check, p99", (feed) => formatCheckMs(feed.check_ms_p99, feed.check_ms_p99_above), null],
  ["Failed checks", (feed) => (feed.failures ? (feed.failures.timeout ?? 0) + (feed.failures.error ?? 0) : null), 0],
  ["`relist` lines", (feed) => feed.lines?.relist, 0],
];

function feedCell(entry, [, read, decimals]) {
  if (!entry?.feed) return NO_VALUE;
  if (read === null) {
    const share = repeatShare(entry);
    return share === null ? NO_VALUE : `${(share * 100).toFixed(decimals)}%`;
  }
  const value = read(entry.feed);
  if (value === null || value === undefined) return NO_VALUE;
  if (decimals === null) return value;
  return decimals === 0 ? formatCount(value) : value.toFixed(decimals);
}

function feedTable(beforeEntries, afterEntries) {
  if (![...beforeEntries, ...afterEntries].some((entry) => entry.feed)) return [];
  const key = (entry) => `${entry.group}\t${entry.step}`;
  const afterByKey = new Map(afterEntries.map((entry) => [key(entry), entry]));
  const lines = [
    "Change feed, before → after:",
    "",
    `| Step | ${FEED_COLUMNS.map(([title]) => title).join(" | ")} |`,
    `|---|${FEED_COLUMNS.map(() => "---").join("|")}|`,
  ];
  for (const before of beforeEntries) {
    const after = afterByKey.get(key(before));
    const cells = FEED_COLUMNS.map((column) => `${feedCell(before, column)} → ${feedCell(after, column)}`);
    lines.push(`| \`${before.step}\` | ${cells.join(" | ")} |`);
  }
  return [...lines, ""];
}

// Sent before and after, for the large group's steps both runs measured.
function sentTable(beforeEntries, afterEntries) {
  const key = (entry) => `${entry.group}\t${entry.step}`;
  const afterByKey = new Map(largeEntries(afterEntries).map((entry) => [key(entry), entry]));
  const rows = largeEntries(beforeEntries).flatMap((before) => {
    const after = afterByKey.get(key(before));
    if (!after) return [];
    const gate = (entry) => (bytesGate(entry).pass ? "pass" : "miss");
    return [`| \`${before.step}\` | ${formatBytes(before.tx_bytes)} → ${formatBytes(after.tx_bytes)} | ${gate(before)} → ${gate(after)} |`];
  });
  if (!rows.length) return [];
  return ["Bytes sent by the mount (large group):", "", "| Step | Sent before → after | Gate before → after |", "|---|---|---|", ...rows, ""];
}

export function renderComparison(before, after) {
  const lines = ["# Mount benchmark: before and after", ""];
  lines.push(`Before: ${historyLine(before.header ?? {}).slice(2)}`, `After: ${historyLine(after.header ?? {}).slice(2)}`, "");
  const differences = headerDifferences(before.header ?? {}, after.header ?? {});
  if (differences.length) lines.push("Header differences:", "", ...differences, "");
  const beforeProfiles = Object.keys(before.profiles ?? {});
  const afterProfiles = Object.keys(after.profiles ?? {});
  const shared = beforeProfiles.filter((profile) => afterProfiles.includes(profile));
  const skipped = [...new Set([...beforeProfiles, ...afterProfiles])].filter((profile) => !shared.includes(profile));
  for (const profile of skipped) {
    lines.push(`Skipped profile \`${profile}\`: only the ${beforeProfiles.includes(profile) ? "before" : "after"} run has it.`, "");
  }
  for (const profile of shared) {
    lines.push(...profileTable(profile, before.profiles[profile], after.profiles[profile]));
    lines.push(...routesList(before.profiles[profile], after.profiles[profile]));
    lines.push(...feedTable(before.profiles[profile], after.profiles[profile]));
    lines.push(...sentTable(before.profiles[profile], after.profiles[profile]));
  }
  return lines.join("\n");
}

function readResults(path) {
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch (error) {
    console.error(`compare.mjs: cannot read ${path}: ${error.message}`);
    process.exit(USAGE_EXIT);
  }
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  if (process.argv.length !== 4) {
    console.error("usage: node compare.mjs BEFORE/results.json AFTER/results.json");
    process.exit(USAGE_EXIT);
  }
  const [before, after] = process.argv.slice(2).map(readResults);
  process.stdout.write(renderComparison(before, after));
}
