// Compares two benchmark runs.
//   node compare.mjs BEFORE/results.json AFTER/results.json
// Prints the header differences (when there are any), then one table per benchmark profile both
// runs have, with the real-S3 run when both have it. Exit 0; exit 2 for a missing or unreadable file.
// No gate: it shows times and ratios, never a verdict on them.
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { REAL_S3 } from "./steps.mjs";
import { bytesGate, formatBytes, historyLine, largeEntries } from "./report.mjs";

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
