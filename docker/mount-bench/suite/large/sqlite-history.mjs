// node sqlite-history.mjs DIR: 50 single-row commits into the database in DIR, a folder with
// history on (on the mount), as sqlite.mjs commits them. Reported only: it shows what a long
// history costs (Postgres sizes, the delete queue), and the compared SQLite step keeps its own
// commit count with history off. On the mount it samples the rows of `object_deletes` every
// SAMPLE_EVERY commits through the request channel (run.sh asks Postgres); the waits are
// left out of the step's time like the counter requests.
import { join } from "node:path";
import { request } from "./channel.mjs";
import { FIXTURE_FILES, countersWanted, printResult } from "./common.mjs";
import { commitRows } from "./sqlite.mjs";

const COMMITS = 50;
const SAMPLE_EVERY = 10;

const samples = [];
async function sampleQueue(commits) {
  const answer = await request("object-deletes");
  const rows = Number(answer);
  if (!Number.isInteger(rows)) throw new Error(`the object-deletes request answered '${answer}'`);
  samples.push({ commits, rows });
}

const dir = process.argv[2];
if (!dir) {
  console.error("usage: node sqlite-history.mjs DIR");
  process.exit(2);
}
const sampling = countersWanted();
if (sampling) await sampleQueue(0);
const afterCommit = sampling ? async (done) => done % SAMPLE_EVERY === 0 && (await sampleQueue(done)) : null;
const { fileBytes } = await commitRows(join(dir, FIXTURE_FILES.sqlite), COMMITS, { afterCommit });
printResult({
  // Not counted: the step is reported only, never gated on its bytes.
  changed_bytes: null,
  saves_expected: COMMITS,
  file_bytes: fileBytes,
  commits: COMMITS,
  object_deletes_rows: sampling ? samples : null,
});
