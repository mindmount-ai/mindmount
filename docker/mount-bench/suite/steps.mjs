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
};

export const GROUPS = ["npm", "git", "grep"];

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
    console.error(`usage: node steps.mjs <${GROUPS.join("|")}|--profiles>`);
    process.exit(2);
  }
}
