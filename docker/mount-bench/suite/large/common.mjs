// What the large-file scenarios share: sizes, the seeded generator, the files' names and the
// one-line result each scenario prints.
import { readFileSync } from "node:fs";
import { channelSeconds } from "./channel.mjs";

export const GIB = 2 ** 30;
export const MIB = 2 ** 20;
export const PAGE_BYTES = 4096;
// --smoke divides every size by this (run.sh sets BENCH_SIZE_DIVISOR, 1 for a full run).
const divisor = Number(process.env.BENCH_SIZE_DIVISOR);
if (!Number.isInteger(divisor) || divisor < 1) throw new Error(`BENCH_SIZE_DIVISOR must be a positive integer, not ${process.env.BENCH_SIZE_DIVISOR}`);

export const LOG_BYTES = GIB / divisor;
export const RANDOM_BYTES = GIB / divisor;
export const SQLITE_BYTES = (100 * MIB) / divisor;
export const CSV_BYTES = 200_000_000 / divisor;
// Not divided under --smoke: the step measures a file below the mount's 8 MiB whole-file limit
// and over the server's 4 MiB chunk, and a smoke size would fall under the inline limit.
export const SMALL_BYTES = 6 * MIB;
// The server's chunk size: a small commit changes one chunk.
export const CHUNK_BYTES = 4 * MIB;

// The step's file inside the scenario's folder, by fixture kind.
export const FIXTURE_FILES = { log: "log.txt", random: "random.bin", small: "small.bin", sqlite: "data.db", csv: "data.csv" };

// Set by run.sh, which owns the default.
export function sqliteCommits() {
  const commits = Number(process.env.BENCH_SQLITE_COMMITS);
  if (!Number.isInteger(commits) || commits < 1) throw new Error("BENCH_SQLITE_COMMITS must be a positive integer");
  return commits;
}

// Counters are read through run.sh on the mount only; on local disk there is no mount to ask.
export const countersWanted = () => process.env.BENCH_COUNTERS === "1";

// mulberry32: a small seeded generator, so every run makes the same files and offsets.
export function seeded(seed) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return (t ^ (t >>> 14)) >>> 0;
  };
}

export function fillRandom(buffer, next) {
  const whole = buffer.length - (buffer.length % 4);
  for (let i = 0; i < whole; i += 4) buffer.writeUInt32LE(next(), i);
  for (let i = whole; i < buffer.length; i++) buffer[i] = next() & 0xff;
  return buffer;
}

// The one JSON line a scenario prints, which run-suite.sh reads.
export function printResult({ changed_bytes, saves_expected, file_bytes, open_rx_bytes = null, ...rest }) {
  console.log(JSON.stringify({ changed_bytes, saves_expected, file_bytes, open_rx_bytes, ...rest, channel_seconds: channelSeconds() }));
}

// The small commit of the re-read steps: one page, written by another writer before the step,
// inside a chunk in the middle of the file (a chunk boundary plus two pages), from a fixed seed.
const COMMIT_SEED = 4242;
const COMMIT_PAGES_INTO_CHUNK = 2;
export const commitOffset = (size) => Math.floor(size / 2 / CHUNK_BYTES) * CHUNK_BYTES + COMMIT_PAGES_INTO_CHUNK * PAGE_BYTES;
export const commitPage = () => fillRandom(Buffer.alloc(PAGE_BYTES), seeded(COMMIT_SEED));

// The mount's status file in the runner (run-suite.sh's MOUNT_ROOT); local disk has none.
const MOUNT_ROOT = "/share/fs/";
const MOUNT_STATUS = `${MOUNT_ROOT}.mindmount/status`;

export const onMount = (dir) => dir.startsWith(MOUNT_ROOT);

// The mount's request counters by kind (its `requests:` line) and the bytes its content cache
// holds (`cache_bytes: held/capacity`), from its status file.
export function mountStatus() {
  const lines = readFileSync(MOUNT_STATUS, "utf8").split("\n");
  const requests = lines.find((text) => text.startsWith("requests:")) ?? "";
  const cache = /^cache_bytes: (\d+)\//.exec(lines.find((text) => text.startsWith("cache_bytes:")) ?? "");
  return {
    requests: Object.fromEntries([...requests.matchAll(/(\w+)=(\d+)/g)].map((match) => [match[1], Number(match[2])])),
    cacheBytes: cache ? Number(cache[1]) : null,
  };
}
