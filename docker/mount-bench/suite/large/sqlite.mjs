// node sqlite.mjs DIR [--count-pages]: BENCH_SQLITE_COMMITS single-row inserts into the database,
// each its own transaction, with SQLite's default rollback journal and synchronous setting (so
// each commit syncs the journal and the database).
// Timed run: prints BENCH_SQLITE_CHANGED_BYTES, the changed bytes the counting pass found.
// --count-pages (local disk, untimed): hashes every page before and after each commit and prints
// the summed size of the pages that changed; SQLite writes the same pages for the same file and
// statements, so the mount's run changes as many.
import { DatabaseSync } from "node:sqlite";
import { closeSync, fstatSync, openSync, readSync } from "node:fs";
import { hash } from "node:crypto";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { FIXTURE_FILES, MIB, fillRandom, printResult, seeded, sqliteCommits } from "./common.mjs";

const SEED = 512;
const ROW_BODY_BYTES = 100;
const HASH_BYTES = 16;

// The md5 of each page, as one buffer of 16 bytes per page.
function pageHashes(path, pageBytes) {
  const fd = openSync(path, "r");
  try {
    const size = fstatSync(fd).size;
    const hashes = Buffer.alloc((size / pageBytes) * HASH_BYTES);
    const chunk = Buffer.alloc(MIB);
    for (let offset = 0; offset < size; ) {
      const read = readSync(fd, chunk, 0, Math.min(MIB, size - offset), offset);
      for (let page = 0; page * pageBytes < read; page++) {
        hash("md5", chunk.subarray(page * pageBytes, (page + 1) * pageBytes), "buffer").copy(hashes, ((offset / pageBytes) + page) * HASH_BYTES);
      }
      offset += read;
    }
    return hashes;
  } finally {
    closeSync(fd);
  }
}

function changedPages(before, after) {
  let changed = 0;
  for (let page = 0; page * HASH_BYTES < after.length; page++) {
    const was = before.subarray(page * HASH_BYTES, (page + 1) * HASH_BYTES);
    if (was.length === 0 || !was.equals(after.subarray(page * HASH_BYTES, (page + 1) * HASH_BYTES))) changed++;
  }
  return changed;
}

function fileSize(path) {
  const fd = openSync(path, "r");
  try {
    return fstatSync(fd).size;
  } finally {
    closeSync(fd);
  }
}

// `commits` single-row inserts into the database at `path`, each its own transaction. With
// countPages, the summed size of the pages each commit changed; afterCommit(n) runs after the
// nth commit. Answers { changedBytes, fileBytes }.
export async function commitRows(path, commits, { countPages = false, afterCommit = null } = {}) {
  const next = seeded(SEED);
  const body = Buffer.alloc(ROW_BODY_BYTES);
  const database = new DatabaseSync(path);
  const pageBytes = database.prepare("PRAGMA page_size").get().page_size;
  const insert = database.prepare("INSERT INTO rows(body) VALUES (?)");
  let changedBytes = 0;
  let hashes = countPages ? pageHashes(path, pageBytes) : null;
  for (let commit = 0; commit < commits; commit++) {
    insert.run(fillRandom(body, next));
    if (countPages) {
      const after = pageHashes(path, pageBytes);
      changedBytes += changedPages(hashes, after) * pageBytes;
      hashes = after;
    }
    if (afterCommit) await afterCommit(commit + 1);
  }
  database.close();
  return { changedBytes, fileBytes: fileSize(path) };
}

// Run as a command, not imported.
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [dir, flag] = process.argv.slice(2);
  if (!dir || (flag !== undefined && flag !== "--count-pages")) {
    console.error("usage: node sqlite.mjs DIR [--count-pages]");
    process.exit(2);
  }
  const countPages = flag === "--count-pages";
  const commits = sqliteCommits();
  if (!countPages && !process.env.BENCH_SQLITE_CHANGED_BYTES) throw new Error("BENCH_SQLITE_CHANGED_BYTES is not set");
  const { changedBytes, fileBytes } = await commitRows(join(dir, FIXTURE_FILES.sqlite), commits, { countPages });
  printResult({
    changed_bytes: countPages ? changedBytes : Number(process.env.BENCH_SQLITE_CHANGED_BYTES),
    // One save of the database per commit; the journal's saves come on top.
    saves_expected: commits,
    file_bytes: fileBytes,
    commits,
  });
}
