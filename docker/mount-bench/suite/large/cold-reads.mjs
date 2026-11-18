// node cold-reads.mjs DIR: 256 reads of 4,096 bytes at seeded, distinct, 4 KiB-aligned offsets of
// the random file, which this mount has not read yet (it arrived through the API). Each read is
// timed; the result line has the median and, with enough reads to have one, the p99 (ms).
import { closeSync, fstatSync, openSync, readSync } from "node:fs";
import { join } from "node:path";
import { FIXTURE_FILES, PAGE_BYTES, printResult, seeded } from "./common.mjs";

const SEED = 8192;
const READS = 256;
// A p99 of fewer reads would be the slowest read or two under another name.
const P99_MIN_READS = 100;
const NS_PER_MS = 1e6;

// The nearest-rank quantile of sorted values.
const quantile = (sorted, q) => sorted[Math.min(sorted.length - 1, Math.ceil(q * sorted.length) - 1)];

const path = join(process.argv[2], FIXTURE_FILES.random);
const fd = openSync(path, "r");
const size = fstatSync(fd).size;
const next = seeded(SEED);
const pages = size / PAGE_BYTES;
const offsets = new Set();
while (offsets.size < READS) offsets.add((next() % pages) * PAGE_BYTES);
const page = Buffer.alloc(PAGE_BYTES);
const timesMs = [];
for (const offset of offsets) {
  const started = process.hrtime.bigint();
  const read = readSync(fd, page, 0, PAGE_BYTES, offset);
  timesMs.push(Number(process.hrtime.bigint() - started) / NS_PER_MS);
  if (read !== PAGE_BYTES) throw new Error(`read ${read} bytes at ${offset}, not ${PAGE_BYTES}`);
}
closeSync(fd);
timesMs.sort((a, b) => a - b);
const round = (ms) => Number(ms.toFixed(3));
printResult({
  changed_bytes: 0,
  saves_expected: 0,
  file_bytes: size,
  reads: READS,
  read_ms_median: round(quantile(timesMs, 0.5)),
  read_ms_p99: READS >= P99_MIN_READS ? round(quantile(timesMs, 0.99)) : null,
});
