// The requests sent between two snapshots: node delta.mjs BEFORE.json AFTER.json
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

export function delta(before, after) {
  const grown = {};
  for (const [key, value] of Object.entries(after)) {
    const difference = value - (before[key] ?? 0);
    if (difference > 0) grown[key] = difference;
  }
  return grown;
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [before, after] = process.argv.slice(2).map((path) => JSON.parse(readFileSync(path, "utf8")));
  console.log(JSON.stringify(delta(before, after)));
}
