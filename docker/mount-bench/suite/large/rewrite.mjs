// node rewrite.mjs DIR --change|--insert: an editor's save of the CSV. Reads the file into memory,
// changes one line in place (same length) or inserts one line after line 10, then opens it with
// O_TRUNC and writes it all.
import { closeSync, openSync, readFileSync, writeSync } from "node:fs";
import { join } from "node:path";
import { FIXTURE_FILES, printResult } from "./common.mjs";

const WRITE_CHUNK_BYTES = 1024 * 1024;
const CHANGED_LINE_INDEX = 1000;
const INSERT_AFTER_LINE = 10;
const NEWLINE = 0x0a;

const [dir, mode] = process.argv.slice(2);
if (!dir || !["--change", "--insert"].includes(mode)) {
  console.error("usage: node rewrite.mjs DIR --change|--insert");
  process.exit(2);
}
const path = join(dir, FIXTURE_FILES.csv);

// The offset just after the nth newline.
function startOfLine(buffer, lineIndex) {
  let offset = 0;
  for (let line = 0; line < lineIndex; line++) offset = buffer.indexOf(NEWLINE, offset) + 1;
  return offset;
}

const original = readFileSync(path);
let rewritten;
let changedBytes;
if (mode === "--change") {
  const start = startOfLine(original, CHANGED_LINE_INDEX);
  const end = original.indexOf(NEWLINE, start) + 1;
  rewritten = Buffer.from(original);
  // The last character of the row, flipped between two hex digits.
  const last = end - 2;
  rewritten[last] = rewritten[last] === 0x30 ? 0x31 : 0x30;
  changedBytes = end - start;
} else {
  const start = startOfLine(original, INSERT_AFTER_LINE);
  const end = original.indexOf(NEWLINE, start) + 1;
  const line = Buffer.from(original.subarray(start, end));
  line[line.length - 2] = line[line.length - 2] === 0x30 ? 0x31 : 0x30;
  rewritten = Buffer.concat([original.subarray(0, start), line, original.subarray(start)]);
  changedBytes = line.length;
}

const fd = openSync(path, "w");
for (let written = 0; written < rewritten.length; ) {
  written += writeSync(fd, rewritten, written, Math.min(WRITE_CHUNK_BYTES, rewritten.length - written));
}
closeSync(fd);
printResult({ changed_bytes: changedBytes, saves_expected: 1, file_bytes: original.length });
