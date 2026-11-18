// node copy.mjs DIR: `cp` of the random file to `<name>.copy` in the same folder. On the mount a
// whole-file copy_file_range is one copy request and writes no chunk; the result line says how
// many copy requests the mount made (from its status file) and checks the copy's size.
import { statSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { join } from "node:path";
import { FIXTURE_FILES, mountStatus, onMount, printResult } from "./common.mjs";

const dir = process.argv[2];
const source = join(dir, FIXTURE_FILES.random);
const target = `${source}.copy`;
const copies = () => (onMount(dir) ? (mountStatus().requests.copy ?? null) : null);

const before = copies();
const done = spawnSync("cp", [source, target], { stdio: ["ignore", "ignore", "inherit"] });
if (done.status !== 0) throw new Error(`cp exited with ${done.status ?? done.signal}`);
const after = copies();
const size = statSync(source).size;
if (statSync(target).size !== size) throw new Error(`the copy has ${statSync(target).size} bytes, not ${size}`);
printResult({
  changed_bytes: 0,
  saves_expected: 1,
  file_bytes: size,
  copy_requests: before === null ? null : after - before,
});
