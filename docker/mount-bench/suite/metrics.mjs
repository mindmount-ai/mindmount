// The server's request counts and time by "METHOD route": node metrics.mjs URL prints them as JSON, and node metrics.mjs --object-bytes URL the object-storage bytes written.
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

// The bytes the server wrote to object storage so far, by how: uploaded by the server, or copied
// inside object storage. A server without the counter has none: both are 0.
const OBJECT_BYTES_METRIC = "mindmount_object_bytes_written_total{";

export function parseObjectBytes(text) {
  const bytes = { uploaded: 0, copied: 0 };
  for (const line of text.split("\n")) {
    if (!line.startsWith(OBJECT_BYTES_METRIC)) continue;
    const how = /how="([^"]*)"/.exec(line)?.[1];
    if (how in bytes) bytes[how] += Number(line.slice(line.lastIndexOf("}") + 1).trim().split(/\s+/)[0]);
  }
  return bytes;
}

export async function fetchObjectBytes(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(FETCH_TIMEOUT_MS) });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return parseObjectBytes(await response.text());
}

// One snapshot of the server's /metrics, parsed.
export async function fetchMetrics(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(FETCH_TIMEOUT_MS) });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return parseMetrics(await response.text());
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const objectBytes = process.argv[2] === "--object-bytes";
  const url = process.argv[objectBytes ? 3 : 2];
  try {
    console.log(JSON.stringify(await (objectBytes ? fetchObjectBytes(url) : fetchMetrics(url))));
  } catch (error) {
    console.error(`cannot read metrics from ${url}: ${error.cause?.code ?? error.message}`);
    process.exit(1);
  }
}
