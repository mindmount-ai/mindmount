// The request channel, as run-suite.sh's request(): a request word written to /out/request, an
// answer read from /out/request.done once run.sh has served it.
import { existsSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";

const OUT = "/out";
const REQUEST_LIMIT_MS = 300_000;
const POLL_MS = 50;

let waitedMs = 0;

export async function request(word) {
  const startedAt = Date.now();
  const deadline = startedAt + REQUEST_LIMIT_MS;
  rmSync(`${OUT}/request.done`, { force: true });
  // Renamed into place, so run.sh never reads a half-written request.
  writeFileSync(`${OUT}/request.tmp`, `${word}\n`);
  renameSync(`${OUT}/request.tmp`, `${OUT}/request`);
  while (!existsSync(`${OUT}/request.done`)) {
    if (Date.now() > deadline) throw new Error(`no answer to the '${word}' request within ${REQUEST_LIMIT_MS / 1000} s`);
    await new Promise((resolve) => setTimeout(resolve, POLL_MS));
  }
  const answer = readFileSync(`${OUT}/request.done`, "utf8").trim();
  rmSync(`${OUT}/request.done`, { force: true });
  waitedMs += Date.now() - startedAt;
  return answer;
}

// The mount container's eth0 byte counts.
export async function counters() {
  const answer = await request("counters");
  const [tx, rx] = answer.split(/\s+/).map(Number);
  if (!Number.isFinite(tx) || !Number.isFinite(rx)) throw new Error(`the counters request answered '${answer}'`);
  return { tx, rx };
}

// Time spent waiting for answers, which the report leaves out of a step's time.
export const channelSeconds = () => Number((waitedMs / 1000).toFixed(3));
