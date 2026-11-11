// Prints the server's request counts by "METHOD route" as JSON: node metrics.mjs URL
import { pathToFileURL } from "node:url";

const REQUESTS_METRIC = "agent_fs_http_requests_total{";
const LABEL = /(\w+)="([^"]*)"/g;

export function parseRequestCounts(text) {
  const counts = {};
  for (const line of text.split("\n")) {
    if (!line.startsWith(REQUESTS_METRIC)) continue;
    const labels = Object.fromEntries([...line.matchAll(LABEL)].map((m) => [m[1], m[2]]));
    const key = `${labels.method} ${labels.route}`;
    counts[key] = (counts[key] ?? 0) + Number(line.slice(line.lastIndexOf(" ") + 1));
  }
  return counts;
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const url = process.argv[2];
  try {
    const response = await fetch(url);
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    console.log(JSON.stringify(parseRequestCounts(await response.text())));
  } catch (error) {
    console.error(`cannot read metrics from ${url}: ${error.cause?.code ?? error.message}`);
    process.exit(1);
  }
}
