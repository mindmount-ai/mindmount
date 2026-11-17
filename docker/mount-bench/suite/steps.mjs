// The timed steps' names, the contract between run-suite.sh (which logs them) and the report.
// node steps.mjs GROUP prints a group's names one per line; node steps.mjs --profiles prints the
// benchmark profiles every run measures, in order.
import { pathToFileURL } from "node:url";

export const STEPS = {
  npm: [
    "npm ci",
    "npm install after the bump",
    "npm install again",
    "rm -rf node_modules",
    "cp -r node_modules",
  ],
  git: ["git clone", "git status", "git checkout", "rm -rf the clone"],
  grep: ["cold grep -r", "warm grep -r", "find -type f", "ls -lR"],
  large: [
    "append 1 KB to a 1 GiB log",
    "SQLite single-row commits on a 100 MB database",
    "256 random 4 KiB writes across 1 GiB",
    "rewrite a 200 MB CSV, one line changed",
    "rewrite a 200 MB CSV, one line inserted",
    "a second mount re-reads the 1 GiB file after a small commit",
    "cp a 1 GiB file",
    "cold random 4 KiB reads across 1 GiB",
    "re-read a 6 MiB file after a small commit",
    "SQLite, 50 commits with history on",
  ],
};

// Large steps with no limit to gate on: reads, a copy by reference and the long-history SQLite
// run. The report lists them in their own table, reported only, never against the bytes gate.
export const REPORTED_ONLY_STEPS = [
  "a second mount re-reads the 1 GiB file after a small commit",
  "cp a 1 GiB file",
  "cold random 4 KiB reads across 1 GiB",
  "re-read a 6 MiB file after a small commit",
  "SQLite, 50 commits with history on",
];

export const GROUPS = ["npm", "git", "grep"];

// Run only when asked for (run.sh --group NAME): a default run never starts them, since they move
// gigabytes.
export const OPT_IN_GROUPS = ["large"];

export const PROFILES_IN_ORDER = ["local", "cloud-like", "remote-mount"];

// Run only when a bucket is given, after the other profiles.
export const REAL_S3 = "real-s3";

// Run as a command, not imported (node -e has no argv[1]).
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const arg = process.argv[2];
  if (arg === "--profiles") {
    console.log(PROFILES_IN_ORDER.join("\n"));
  } else if (Object.hasOwn(STEPS, arg ?? "")) {
    console.log(STEPS[arg].join("\n"));
  } else {
    console.error(`usage: node steps.mjs <${[...GROUPS, ...OPT_IN_GROUPS].join("|")}|--profiles>`);
    process.exit(2);
  }
}
