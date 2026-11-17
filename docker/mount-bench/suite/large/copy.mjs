// node copy.mjs DIR: `cp` of the random file to `<name>.copy` in the same folder. On the mount a
// whole-file copy_file_range is one copy request and writes no chunk; the result line says how
// many copy requests the mount made (from its status file) and checks the copy's size.
import { readFileSync, statSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { join } from "node:path";
import { FIXTURE_FILES, mountRequests, printResult } from "./common.mjs";

// The mount's root in the runner (run-suite.sh's MOUNT_ROOT); local disk has no status file.
const MOUNT_STATUS = "/share/fs/.mindmount/status";

const dir = process.argv[2];
const source = join(dir, FIXTURE_FILES.random);
const target = `${source}.copy`;
const onMount = dir.startsWith("/share/fs/");
const copies = () => (onMount ? (mountRequests(readFileSync(MOUNT_STATUS, "utf8")).copy ?? null) : null);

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
