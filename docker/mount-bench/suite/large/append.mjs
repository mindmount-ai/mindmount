// node append.mjs DIR: opens the log read-write, appends 1,024 bytes at its end, fsyncs, closes.
import { closeSync, fstatSync, fsyncSync, openSync, writeSync } from "node:fs";
import { join } from "node:path";
import { counters } from "./channel.mjs";
import { FIXTURE_FILES, countersWanted, printResult } from "./common.mjs";

const APPEND_BYTES = 1024;

const path = join(process.argv[2], FIXTURE_FILES.log);
const before = countersWanted() ? await counters() : null;
const fd = openSync(path, "r+");
const afterOpen = countersWanted() ? await counters() : null;
const size = fstatSync(fd).size;
writeSync(fd, Buffer.alloc(APPEND_BYTES, "x"), 0, APPEND_BYTES, size);
fsyncSync(fd);
closeSync(fd);
printResult({
  changed_bytes: APPEND_BYTES,
  saves_expected: 1,
  file_bytes: size,
  open_rx_bytes: before && afterOpen.rx - before.rx,
});
