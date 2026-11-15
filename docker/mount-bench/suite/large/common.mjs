// What the large-file scenarios share: sizes, the seeded generator, the files' names and the
// one-line result each scenario prints.
import { channelSeconds } from "./channel.mjs";

export const GIB = 2 ** 30;
export const MIB = 2 ** 20;
export const PAGE_BYTES = 4096;
// --smoke divides every size by this (run.sh sets BENCH_SIZE_DIVISOR, 1 for a full run).
const divisor = Number(process.env.BENCH_SIZE_DIVISOR);
if (!Number.isInteger(divisor) || divisor < 1) throw new Error(`BENCH_SIZE_DIVISOR must be a positive integer, not ${process.env.BENCH_SIZE_DIVISOR}`);

export const LOG_BYTES = GIB / divisor;
export const RANDOM_BYTES = GIB / divisor;
export const SQLITE_BYTES = (512 * MIB) / divisor;
export const CSV_BYTES = 200_000_000 / divisor;

// The step's file inside the scenario's folder, by fixture kind.
export const FIXTURE_FILES = { log: "log.txt", random: "random.bin", sqlite: "data.db", csv: "data.csv" };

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
