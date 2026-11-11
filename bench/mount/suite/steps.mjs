// The step names are the contract between run-suite.sh (which writes them) and the report.
// `node steps.mjs npm` prints one scenario's names, one per line, for the bash suite.
import { pathToFileURL } from "node:url";

export const STEPS = {
  npm: [
    "npm ci",
    "find node_modules",
    "npm install after the bump",
    "npm install again",
    "rm -rf node_modules",
    "cp -r node_modules",
    "rm -rf node_modules again",
  ],
  git: ["git clone", "git status", "git checkout", "rm -rf the clone"],
  grep: ["cold grep -r", "warm grep -r", "find -type f", "ls -lR"],
};

export const PLACES = ["local", "mount"];

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const names = STEPS[process.argv[2]];
  if (!names) {
    console.error(`usage: node steps.mjs <${Object.keys(STEPS).join("|")}>`);
    process.exit(2);
  }
  console.log(names.join("\n"));
}
