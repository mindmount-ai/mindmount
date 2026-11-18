// The re-read steps: another writer commits one page, then this mount reads the whole file.
//   node reread.mjs commit FILE [API_URL SERVER_PATH]   untimed set-up: the small commit. With
//       the API, a delta write (`PATCH`, If-Match), as another mount sends it, so this mount's
//       cache still holds the old version; on local disk, a write of the page in place.
//   node reread.mjs read DIR KIND   the timed step: reads the file once from start to end and
//       checks that it sees the commit (a stale read fails the step).
import { closeSync, fstatSync, openSync, readSync, writeSync } from "node:fs";
import { join } from "node:path";
import { FIXTURE_FILES, MIB, PAGE_BYTES, commitOffset, commitPage, mountStatus, onMount, printResult } from "./common.mjs";

// librsync's delta format (crates/mindmount-proto/src/delta.rs): magic, COPY of 8-byte offset
// and 8-byte length, LITERAL with a 4-byte length, END.
const DELTA_MAGIC = Buffer.from([0x72, 0x73, 0x02, 0x36]);
const COPY_N8_N8 = 0x54;
const LITERAL_N4 = 0x43;
const END = 0x00;
const READ_PIECE_BYTES = MIB;

function copyCommand(offset, length) {
  const command = Buffer.alloc(17);
  command[0] = COPY_N8_N8;
  command.writeBigUInt64BE(BigInt(offset), 1);
  command.writeBigUInt64BE(BigInt(length), 9);
  return command;
}

function literalCommand(bytes) {
  const header = Buffer.alloc(5);
  header[0] = LITERAL_N4;
  header.writeUInt32BE(bytes.length, 1);
  return Buffer.concat([header, bytes]);
}

// The file with `page` at `offset`, as a delta of its current version.
function pageDelta(size, offset, page) {
  return Buffer.concat([
    DELTA_MAGIC,
    copyCommand(0, offset),
    literalCommand(page),
    copyCommand(offset + page.length, size - offset - page.length),
    Buffer.from([END]),
  ]);
}

async function commitThroughApi(apiUrl, serverPath) {
  const stat = await fetch(`${apiUrl}/v1/stat?path=${encodeURIComponent(serverPath)}`);
  if (!stat.ok) throw new Error(`stat ${serverPath} answered ${stat.status}`);
  const { size_bytes: size, etag } = await stat.json();
  const page = commitPage();
  const response = await fetch(`${apiUrl}/v1/files${serverPath}`, {
    method: "PATCH",
    headers: { "if-match": etag },
    body: pageDelta(size, commitOffset(size), page),
  });
  if (!response.ok) throw new Error(`PATCH ${serverPath} answered ${response.status}: ${await response.text()}`);
}

function commitInPlace(file) {
  const fd = openSync(file, "r+");
  try {
    writeSync(fd, commitPage(), 0, PAGE_BYTES, commitOffset(fstatSync(fd).size));
  } finally {
    closeSync(fd);
  }
}

function readWhole(file) {
  const fd = openSync(file, "r");
  try {
    const size = fstatSync(fd).size;
    const offset = commitOffset(size);
    const piece = Buffer.alloc(READ_PIECE_BYTES);
    let seen = null;
    let read = 0;
    for (let bytes; (bytes = readSync(fd, piece, 0, READ_PIECE_BYTES, read)) > 0; read += bytes) {
      // The commit's page lies inside one piece: both are page-aligned and a page divides a piece.
      if (offset >= read && offset < read + bytes) seen = Buffer.from(piece.subarray(offset - read, offset - read + PAGE_BYTES));
    }
    if (read !== size) throw new Error(`read ${read} of ${size} bytes`);
    if (!seen?.equals(commitPage())) throw new Error("the re-read did not see the commit");
    return size;
  } finally {
    closeSync(fd);
  }
}

const [mode, ...args] = process.argv.slice(2);
if (mode === "commit" && (args.length === 1 || args.length === 3)) {
  const [file, apiUrl, serverPath] = args;
  if (apiUrl) await commitThroughApi(apiUrl, serverPath);
  else commitInPlace(file);
} else if (mode === "read" && args.length === 2 && Object.hasOwn(FIXTURE_FILES, args[1])) {
  // On the mount, its requests during the read and what its cache held before it, so a re-read
  // that downloads more than the changed chunk shows whether ranges were evicted.
  const before = onMount(args[0]) ? mountStatus() : null;
  const size = readWhole(join(args[0], FIXTURE_FILES[args[1]]));
  const after = before && mountStatus();
  const used = (kind) => (before ? (after.requests[kind] ?? 0) - (before.requests[kind] ?? 0) : null);
  printResult({
    changed_bytes: PAGE_BYTES,
    saves_expected: 0,
    file_bytes: size,
    range_requests: used("range"),
    manifest_requests: used("manifest"),
    get_requests: used("get"),
    cache_bytes_before: before?.cacheBytes ?? null,
  });
} else {
  console.error("usage: node reread.mjs commit FILE [API_URL SERVER_PATH] | node reread.mjs read DIR KIND");
  process.exit(2);
}
