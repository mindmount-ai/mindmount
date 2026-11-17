// node setup.mjs KIND DIR: makes one scenario file in DIR (log, random, sqlite or csv) from a fixed
// seed, and prints its path. Does nothing when the file is already there, so a run makes each
// file once.
import { DatabaseSync } from "node:sqlite";
import { closeSync, existsSync, mkdirSync, openSync, renameSync, rmSync, writeSync } from "node:fs";
import { join } from "node:path";
import { CSV_BYTES, FIXTURE_FILES, LOG_BYTES, PAGE_BYTES, RANDOM_BYTES, SMALL_BYTES, SQLITE_BYTES, fillRandom, seeded } from "./common.mjs";

const SEED = 20261115;
const CHUNK_BYTES = 8 * 2 ** 20;
const FIRST_PRINTABLE = 0x20;
const PRINTABLE_CHARS = 95;
const LOG_LINE_MIN = 40;
const LOG_LINE_SPREAD = 81;
const NEWLINE = 0x0a;
// One row per page: a 4000-byte body leaves no room for a second row in a 4096-byte page.
const SQLITE_BODY_BYTES = 4000;
const CSV_HEADER = "id,value\n";
// A CSV row has a fixed width, so a line changed in place keeps the file's length.
const CSV_ROW_BYTES = 100;
const CSV_ID_DIGITS = 9;
const CSV_HEX_CHARS = CSV_ROW_BYTES - CSV_ID_DIGITS - 2;

function writeChunks(path, totalBytes, fillChunk) {
  const fd = openSync(path, "w");
  try {
    const chunk = Buffer.alloc(CHUNK_BYTES);
    for (let written = 0; written < totalBytes; ) {
      const length = Math.min(CHUNK_BYTES, totalBytes - written);
      fillChunk(chunk.subarray(0, length), written);
      writeSync(fd, chunk, 0, length);
      written += length;
    }
  } finally {
    closeSync(fd);
  }
}

// Random printable lines of 40 to 120 characters; the last line is cut so the size is exact.
function makeLog(path) {
  const next = seeded(SEED);
  let lineLeft = 0;
  let fileLeft = LOG_BYTES;
  writeChunks(path, LOG_BYTES, (chunk) => {
    for (let i = 0; i < chunk.length; i++, fileLeft--) {
      if (lineLeft === 0) lineLeft = LOG_LINE_MIN + (next() % LOG_LINE_SPREAD);
      if (lineLeft === 1 || fileLeft === 1) {
        chunk[i] = NEWLINE;
        lineLeft = 0;
      } else {
        chunk[i] = FIRST_PRINTABLE + (next() % PRINTABLE_CHARS);
        lineLeft--;
      }
    }
  });
}

function makeRandom(path) {
  const next = seeded(SEED);
  writeChunks(path, RANDOM_BYTES, (chunk) => fillRandom(chunk, next));
}

// Its own seed, so its blocks are not the random file's.
function makeSmall(path) {
  const next = seeded(SEED + 1);
  writeChunks(path, SMALL_BYTES, (chunk) => fillRandom(chunk, next));
}

function makeSqlite(path) {
  const next = seeded(SEED);
  const database = new DatabaseSync(path);
  // Only the build is unsafe; neither setting is stored in the file.
  database.exec("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF");
  database.exec("CREATE TABLE rows(id INTEGER PRIMARY KEY, body BLOB)");
  const insert = database.prepare("INSERT INTO rows(body) VALUES (?)");
  const body = Buffer.alloc(SQLITE_BODY_BYTES);
  database.exec("BEGIN");
  for (let row = 0; row < SQLITE_BYTES / PAGE_BYTES; row++) insert.run(fillRandom(body, next));
  database.exec("COMMIT");
  database.close();
}

function makeCsv(path) {
  const next = seeded(SEED);
  const rows = Math.floor(CSV_BYTES / CSV_ROW_BYTES);
  const fd = openSync(path, "w");
  try {
    const rowsPerChunk = 40_000;
    let text = CSV_HEADER;
    for (let row = 0; row < rows; row++) {
      let hex = "";
      while (hex.length < CSV_HEX_CHARS) hex += next().toString(16).padStart(8, "0");
      text += `${String(row).padStart(CSV_ID_DIGITS, "0")},${hex.slice(0, CSV_HEX_CHARS)}\n`;
      if ((row + 1) % rowsPerChunk === 0 || row === rows - 1) {
        writeSync(fd, text);
        text = "";
      }
    }
  } finally {
    closeSync(fd);
  }
}

const MAKERS = { log: makeLog, random: makeRandom, small: makeSmall, sqlite: makeSqlite, csv: makeCsv };

const [kind, dir] = process.argv.slice(2);
if (!Object.hasOwn(MAKERS, kind ?? "") || !dir) {
  console.error(`usage: node setup.mjs <${Object.keys(MAKERS).join("|")}> DIR`);
  process.exit(2);
}
mkdirSync(dir, { recursive: true });
const path = join(dir, FIXTURE_FILES[kind]);
if (!existsSync(path)) {
  // Renamed into place, so a stopped run never leaves a half-made file that looks finished.
  const partial = `${path}.partial`;
  rmSync(partial, { force: true });
  MAKERS[kind](partial);
  renameSync(partial, path);
}
console.log(path);
