// Exits 1 listing every expected step that failed, was skipped or is missing:
// BENCH_SCENARIOS=npm,git node check-complete.mjs STEPS.jsonl
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { parseStepLog } from "./report.mjs";
import { PLACES, STEPS } from "./steps.mjs";

const DEFAULT_SCENARIOS = Object.keys(STEPS).join(",");

export function incompleteSteps(steps, scenarios) {
  const problems = [];
  for (const scenario of scenarios) {
    for (const name of STEPS[scenario] ?? []) {
      for (const place of PLACES) {
        const entry = steps.find((s) => s.scenario === scenario && s.step === name && s.place === place);
        const label = `${scenario} / ${name} (${place})`;
        if (!entry) problems.push(`${label}: missing`);
        else if (entry.skipped) problems.push(`${label}: skipped`);
        else if (entry.exit_code !== 0) problems.push(`${label}: exit code ${entry.exit_code}`);
      }
    }
  }
  return problems;
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const scenarios = (process.env.BENCH_SCENARIOS || DEFAULT_SCENARIOS).split(",");
  const unknown = scenarios.filter((s) => !STEPS[s]);
  if (unknown.length) {
    console.error(`unknown scenario: ${unknown.join(", ")}`);
    process.exit(1);
  }
  let problems;
  try {
    problems = incompleteSteps(parseStepLog(readFileSync(process.argv[2], "utf8")), scenarios);
  } catch (error) {
    console.error(error.message);
    process.exit(1);
  }
  if (problems.length) {
    console.error(`incomplete run:\n${problems.join("\n")}`);
    process.exit(1);
  }
}
