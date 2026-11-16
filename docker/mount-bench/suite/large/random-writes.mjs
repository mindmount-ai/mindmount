// node random-writes.mjs DIR: 256 writes of 4,096 bytes at seeded, distinct, 4 KiB-aligned
// offsets of the random file, one fsync, close.
import { closeSync, fstatSync, fsyncSync, openSync, writeSync } from "node:fs";
import { join } from "node:path";
import { counters } from "./channel.mjs";
import { FIXTURE_FILES, PAGE_BYTES, countersWanted, fillRandom, printResult, seeded } from "./common.mjs";

const SEED = 4096;
const WRITES = 256;

const path = join(process.argv[2], FIXTURE_FILES.random);
const before = countersWanted() ? await counters() : null;
const fd = openSync(path, "r+");
const afterOpen = countersWanted() ? await counters() : null;
const size = fstatSync(fd).size;
const next = seeded(SEED);
const pages = size / PAGE_BYTES;
const offsets = new Set();
while (offsets.size < WRITES) offsets.add((next() % pages) * PAGE_BYTES);
const block = Buffer.alloc(PAGE_BYTES);
for (const offset of offsets) writeSync(fd, fillRandom(block, next), 0, PAGE_BYTES, offset);
fsyncSync(fd);
closeSync(fd);
printResult({
  changed_bytes: WRITES * PAGE_BYTES,
  saves_expected: 1,
  file_bytes: size,
  open_rx_bytes: before && afterOpen.rx - before.rx,
});
