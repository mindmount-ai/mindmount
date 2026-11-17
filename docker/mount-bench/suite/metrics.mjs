// The server's request counts and time by "METHOD route": node metrics.mjs URL prints them as JSON,
// node metrics.mjs --object-storage URL the object-storage bytes written and requests made, and
// node metrics.mjs --feed URL the change feed's counters, gauges and check-time histogram.
import { pathToFileURL } from "node:url";

const REQUESTS_METRIC = "mindmount_http_requests_total{";
const DURATION_SUM_METRIC = "mindmount_http_request_duration_seconds_sum{";
const NOT_FOUND_STATUS = "404";
const FETCH_TIMEOUT_MS = 10_000;
const LABEL = /(\w+)="([^"]*)"/g;

function sample(line, metric) {
  if (!line.startsWith(metric)) return null;
  const labels = Object.fromEntries([...line.matchAll(LABEL)].map((m) => [m[1], m[2]]));
  if (!labels.method || !labels.route) return null;
  const value = Number(line.slice(line.lastIndexOf("}") + 1).trim().split(/\s+/)[0]);
  return { key: `${labels.method} ${labels.route}`, status: labels.status, value };
}

// Every status of a route is summed; `not_found` is the status 404 part of the count.
export function parseMetrics(text) {
  const routes = {};
  const route = (key) => (routes[key] ??= { count: 0, not_found: 0, seconds: 0 });
  for (const line of text.split("\n")) {
    const requests = sample(line, REQUESTS_METRIC);
    if (requests) {
      route(requests.key).count += requests.value;
      if (requests.status === NOT_FOUND_STATUS) route(requests.key).not_found += requests.value;
      continue;
    }
    const duration = sample(line, DURATION_SUM_METRIC);
    if (duration) route(duration.key).seconds += duration.value;
  }
  return routes;
}

// What happened between two snapshots; routes whose count did not change are dropped.
export function diffMetrics(before, after) {
  const diff = {};
  for (const [key, now] of Object.entries(after)) {
    const was = before[key] ?? { count: 0, not_found: 0, seconds: 0 };
    if (now.count === was.count) continue;
    diff[key] = {
      count: now.count - was.count,
      not_found: now.not_found - was.not_found,
      seconds: now.seconds - was.seconds,
    };
  }
  return diff;
}

// What the server did in object storage so far: the bytes it wrote, by how (uploaded by the
// server, or copied inside object storage), and its requests by operation (put, get, delete,
// ...). A server without a counter has none: its bytes are 0, its requests null.
const OBJECT_BYTES_METRIC = "mindmount_object_bytes_written_total{";
const OBJECT_REQUESTS_METRIC = "mindmount_object_requests_total{";

export function parseObjectStorage(text) {
  const storage = { uploaded: 0, copied: 0, requests: {} };
  const value = (line) => Number(line.slice(line.lastIndexOf("}") + 1).trim().split(/\s+/)[0]);
  for (const line of text.split("\n")) {
    if (line.startsWith(OBJECT_BYTES_METRIC)) {
      const how = /how="([^"]*)"/.exec(line)?.[1];
      if (how === "uploaded" || how === "copied") storage[how] += value(line);
    } else if (line.startsWith(OBJECT_REQUESTS_METRIC)) {
      const op = /op="([^"]*)"/.exec(line)?.[1];
      if (op) storage.requests[op] = (storage.requests[op] ?? 0) + value(line);
    }
  }
  if (!Object.keys(storage.requests).length) storage.requests = null;
  return storage;
}

export async function fetchObjectStorage(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(FETCH_TIMEOUT_MS) });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return parseObjectStorage(await response.text());
}

// The change feed's server metrics. Counters and the histogram only grow while the server runs,
// so a step's numbers are the difference of two snapshots (diffFeed); the gauges are as at the
// snapshot. A server without the feed has none: every value is 0.
const FEED = {
  frames: "mindmount_feed_frames_total",
  rows_read: "mindmount_feed_rows_read_total",
  statements: "mindmount_feed_statements_total",
  catch_ups: "mindmount_feed_catch_ups_total",
  start_overs: "mindmount_feed_start_overs_total",
  folders: "mindmount_feed_folders",
  connections: "mindmount_feed_connections",
};
const FEED_LINES_METRIC = "mindmount_feed_lines_total";
const CHECK_SECONDS = "mindmount_feed_check_seconds";
const CHECK_FAILURES_METRIC = "mindmount_feed_check_failures_total";
const FAILURE_REASONS = ["timeout", "error"];
const FEED_GAUGES = ["folders", "connections"];
const LINE_KINDS = ["entry", "gone", "relist", "ended"];

const sampleValue = (line) => Number(line.slice(line.lastIndexOf(line.includes("}") ? "}" : " ") + 1).trim().split(/\s+/)[0]);
const metricName = (line) => line.split(/[{\s]/, 1)[0];

export function parseFeed(text) {
  const feed = {
    checks: 0,
    check_seconds: 0,
    buckets: {},
    lines: Object.fromEntries(LINE_KINDS.map((kind) => [kind, 0])),
    failures: Object.fromEntries(FAILURE_REASONS.map((reason) => [reason, 0])),
  };
  for (const key of Object.keys(FEED)) feed[key] = 0;
  const byName = Object.fromEntries(Object.entries(FEED).map(([key, name]) => [name, key]));
  for (const line of text.split("\n")) {
    if (line.startsWith("#")) continue;
    const name = metricName(line);
    if (name in byName) feed[byName[name]] += sampleValue(line);
    else if (name === FEED_LINES_METRIC) {
      const kind = /kind="([^"]*)"/.exec(line)?.[1];
      if (kind in feed.lines) feed.lines[kind] += sampleValue(line);
    } else if (name === CHECK_FAILURES_METRIC) {
      const reason = /reason="([^"]*)"/.exec(line)?.[1];
      if (reason in feed.failures) feed.failures[reason] += sampleValue(line);
    } else if (name === `${CHECK_SECONDS}_count`) feed.checks += sampleValue(line);
    else if (name === `${CHECK_SECONDS}_sum`) feed.check_seconds += sampleValue(line);
    else if (name === `${CHECK_SECONDS}_bucket`) {
      const le = /le="([^"]*)"/.exec(line)?.[1];
      if (le !== undefined) feed.buckets[le] = (feed.buckets[le] ?? 0) + sampleValue(line);
    }
  }
  return feed;
}

// The quantile q of the checks counted in cumulative buckets {le: count}, read linearly inside
// its bucket (the Prometheus histogram_quantile rule), in seconds: { seconds, above: false }.
// When it falls in the +Inf bucket the histogram cannot tell how far past its top finite bound
// it is: { seconds: that bound, above: true }, never a number read as a measurement. Null
// without checks.
export function bucketQuantile(buckets, q) {
  const bounds = Object.entries(buckets)
    .map(([le, count]) => [le === "+Inf" ? Infinity : Number(le), count])
    .sort((a, b) => a[0] - b[0]);
  const total = bounds.at(-1)?.[1] ?? 0;
  if (total <= 0) return null;
  const rank = q * total;
  let [lower, below] = [0, 0];
  for (const [upper, count] of bounds) {
    if (count >= rank) {
      if (upper === Infinity) return { seconds: lower, above: true };
      const seconds = count === below ? upper : lower + ((upper - lower) * (rank - below)) / (count - below);
      return { seconds, above: false };
    }
    [lower, below] = [upper, count];
  }
  return { seconds: lower, above: true };
}

// What the feed did between two snapshots taken `seconds` apart: counts, rates per second, rows
// read and statements per check, the check time's median and p99 (ms), and the gauges at the end.
// The checks, their rate and their times count failed checks too (a server that records them,
// `outcome="failed"`); `failures` counts them by reason. A median or p99 past the histogram's
// top bound is null, with that bound in `check_ms_median_above` / `check_ms_p99_above`.
export function diffFeed(before, after, seconds) {
  const delta = (key) => after[key] - before[key];
  const checks = delta("checks");
  const buckets = Object.fromEntries(Object.entries(after.buckets).map(([le, count]) => [le, count - (before.buckets[le] ?? 0)]));
  const perSecond = (count) => (seconds > 0 ? count / seconds : null);
  const perCheck = (count) => (checks > 0 ? count / checks : null);
  const quantileMs = (q) => {
    const quantile = bucketQuantile(buckets, q);
    if (quantile === null) return [null, null];
    const ms = quantile.seconds * 1000;
    return quantile.above ? [null, ms] : [ms, null];
  };
  const [medianMs, medianAboveMs] = quantileMs(0.5);
  const [p99Ms, p99AboveMs] = quantileMs(0.99);
  const failures = Object.fromEntries(FAILURE_REASONS.map((reason) => [reason, (after.failures?.[reason] ?? 0) - (before.failures?.[reason] ?? 0)]));
  return {
    window_seconds: seconds,
    checks,
    checks_per_second: perSecond(checks),
    failures,
    check_ms_median: medianMs,
    check_ms_median_above: medianAboveMs,
    check_ms_p99: p99Ms,
    check_ms_p99_above: p99AboveMs,
    rows_read: delta("rows_read"),
    rows_read_per_check: perCheck(delta("rows_read")),
    statements: delta("statements"),
    statements_per_second: perSecond(delta("statements")),
    statements_per_check: perCheck(delta("statements")),
    catch_ups: delta("catch_ups"),
    catch_ups_per_second: perSecond(delta("catch_ups")),
    frames: delta("frames"),
    frames_per_second: perSecond(delta("frames")),
    start_overs: delta("start_overs"),
    lines: Object.fromEntries(LINE_KINDS.map((kind) => [kind, after.lines[kind] - before.lines[kind]])),
    ...Object.fromEntries(FEED_GAUGES.map((key) => [key, after[key]])),
  };
}

export async function fetchFeed(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(FETCH_TIMEOUT_MS) });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return parseFeed(await response.text());
}

// The mount's feed lines of /.mindmount/status (the mount spec's "Status folder"): its counters
// and the number of folders in its feed state. A mount without them has none: null.
const STATUS_LINES = {
  state: /^feed: (\S+)$/m,
  folders: /^feed folders: (\d+)$/m,
  trusted: /^answers trusted by feed: (\d+)$/m,
  repeats: /^repeat requests in subscribed folders: (\d+)$/m,
};

export function parseMountStatus(text) {
  const values = Object.fromEntries(Object.entries(STATUS_LINES).map(([key, pattern]) => [key, pattern.exec(text)?.[1] ?? null]));
  if (values.trusted === null) return null;
  return { state: values.state, folders: Number(values.folders), trusted: Number(values.trusted), repeats: Number(values.repeats) };
}

// A step's mount counters: the difference of two status readings, and the folders at the end.
// A remount between them restarts the counters: then the step has no counts (null).
export function diffMountStatus(before, after) {
  if (!before || !after) return null;
  const delta = (key) => after[key] - before[key];
  if (delta("trusted") < 0 || delta("repeats") < 0) return null;
  return { state: after.state, folders: after.folders, trusted: delta("trusted"), repeats: delta("repeats") };
}

// One snapshot of the server's /metrics, parsed.
export async function fetchMetrics(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(FETCH_TIMEOUT_MS) });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return parseMetrics(await response.text());
}

const MODES = { "--object-storage": fetchObjectStorage, "--feed": fetchFeed };

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const mode = MODES[process.argv[2]];
  const url = process.argv[mode ? 3 : 2];
  try {
    console.log(JSON.stringify(await (mode ?? fetchMetrics)(url)));
  } catch (error) {
    console.error(`cannot read metrics from ${url}: ${error.cause?.code ?? error.message}`);
    process.exit(1);
  }
}
