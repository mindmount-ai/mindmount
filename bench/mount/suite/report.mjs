// Step log + header -> markdown tables, ratios, gate verdict and exit code.
// node report.mjs HEADER.json STEPS.jsonl   (BENCH_GATE=1 makes a failed gate exit 1)
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { PLACES, STEPS } from "./steps.mjs";

export const GREP_GATE_FLOOR_SECONDS = 1;
const RATIO_LIMIT = 5;
const REMOVE_COPY_RATIO_LIMIT = 10;

export const GATES = {
  "npm ci": { scenario: "npm", limit: RATIO_LIMIT },
  "npm install after the bump": { scenario: "npm", limit: RATIO_LIMIT },
  "git clone": { scenario: "git", limit: RATIO_LIMIT },
  "cold grep -r": { scenario: "grep", limit: RATIO_LIMIT },
  "rm -rf node_modules": { scenario: "npm", limit: REMOVE_COPY_RATIO_LIMIT },
  "cp -r node_modules": { scenario: "npm", limit: REMOVE_COPY_RATIO_LIMIT },
};

const FLOORED_STEP = "cold grep -r";
const RATIO_ONE_DECIMAL_BELOW = 10;
// Ratios round up so a missed limit never shows as at or under it.
const ROUNDING_EPSILON = 1e-9;
const NO_VALUE = "-";

// G1 is judged only on its own configuration: production Postgres, the full pinned fixtures and
// plain npm. A run with anything else is not a G1 run, whatever its ratios.
const G1_PG_PROFILE = "production";
const G1_SMOKE = "0";
const G1_KNOWLEDGE_FILES = "5000";
const NO_BIN_LINKS_FLAG = "--no-bin-links";
const FIXTURE_OVERRIDES = ["BENCH_GIT_URL", "BENCH_GIT_REF", "BENCH_GIT_REF2"];

export function parseStepLog(text) {
  const steps = [];
  text.split("\n").forEach((line, index) => {
    if (line.trim() === "") return;
    try {
      const parsed = JSON.parse(line);
      if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error("not a JSON object");
      steps.push(parsed);
    } catch (error) {
      throw new Error(`step log line ${index + 1} is not valid JSON: ${error.message}`);
    }
  });
  return steps;
}

const formatSeconds = (seconds) => `${seconds.toFixed(1)} s`;
const formatCount = (count) => count.toLocaleString("en-US");

function ratioOf(local, mount) {
  if (local === 0) return mount === 0 ? 1 : Infinity;
  return mount / local;
}

function formatRatio(ratio) {
  if (ratio === Infinity) return "∞";
  if (ratio >= RATIO_ONE_DECIMAL_BELOW) return `${Math.ceil(ratio - ROUNDING_EPSILON)}×`;
  return `${(Math.ceil(ratio * 10 - ROUNDING_EPSILON) / 10).toFixed(1)}×`;
}

function formatRequests(requests) {
  const entries = Object.entries(requests ?? {}).sort((a, b) => b[1] - a[1]);
  if (entries.length === 0) return NO_VALUE;
  const total = entries.reduce((sum, [, count]) => sum + count, 0);
  return `${formatCount(total)}: ${entries.map(([key, count]) => `${formatCount(count)} ${key}`).join(", ")}`;
}

function formatTime(entry) {
  if (!entry) return NO_VALUE;
  if (entry.skipped) return "skipped";
  if (entry.exit_code !== 0) return `failed (exit ${entry.exit_code})`;
  return formatSeconds(entry.seconds);
}

const isUsable = (entry) => entry && !entry.skipped && entry.exit_code === 0;
const find = (steps, scenario, name, place) =>
  steps.find((s) => s.scenario === scenario && s.step === name && s.place === place);

function limitText({ limit }, name) {
  return name === FLOORED_STEP ? `max(${limit}×, ${GREP_GATE_FLOOR_SECONDS} s)` : `${limit}×`;
}

function judge(name, { scenario, limit }, steps) {
  const local = find(steps, scenario, name, "local");
  const mount = find(steps, scenario, name, "mount");
  const entries = [local, mount];
  if (entries.some((e) => !e)) return { verdict: "missing", local, mount };
  if (entries.some((e) => e.skipped)) return { verdict: "skipped", local, mount };
  if (entries.some((e) => e.exit_code !== 0)) return { verdict: "failed", local, mount };
  const ratio = ratioOf(local.seconds, mount.seconds);
  const allowed = name === FLOORED_STEP ? Math.max(limit * local.seconds, GREP_GATE_FLOOR_SECONDS) : limit * local.seconds;
  return { verdict: mount.seconds <= allowed ? "pass" : "miss", local, mount, ratio };
}

// Why the header is not a G1 configuration; empty when it is.
export function g1Problems(header) {
  const env = header.bench_env ?? {};
  const shown = (value) => (value === undefined || value === null ? "not recorded" : value);
  const problems = [];
  const profile = header.postgres?.profile;
  if (profile !== G1_PG_PROFILE) problems.push(`the Postgres profile is ${shown(profile)}, not ${G1_PG_PROFILE}`);
  if (env.BENCH_SMOKE !== G1_SMOKE) problems.push(`BENCH_SMOKE is ${shown(env.BENCH_SMOKE)}, not ${G1_SMOKE}`);
  if (!Array.isArray(header.npm_flags)) problems.push("the npm flags are not recorded");
  else if (header.npm_flags.includes(NO_BIN_LINKS_FLAG)) problems.push(`npm ran with ${NO_BIN_LINKS_FLAG}`);
  for (const name of FIXTURE_OVERRIDES) {
    if (name in env) problems.push(`${name} overrides the pinned git fixture`);
  }
  if (env.BENCH_KNOWLEDGE_FILES !== G1_KNOWLEDGE_FILES) {
    problems.push(`BENCH_KNOWLEDGE_FILES is ${shown(env.BENCH_KNOWLEDGE_FILES)}, not ${G1_KNOWLEDGE_FILES}`);
  }
  return problems;
}

// Every failed or skipped step outside the gate table, of the scenarios the log has.
function otherFailedSteps(steps) {
  const rows = [];
  for (const [scenario, names] of Object.entries(STEPS)) {
    if (!steps.some((s) => s.scenario === scenario)) continue;
    for (const name of names) {
      if (GATES[name]?.scenario === scenario) continue;
      for (const place of PLACES) {
        const entry = find(steps, scenario, name, place);
        if (entry && !isUsable(entry)) rows.push({ scenario, name, place, entry });
      }
    }
  }
  return rows;
}

function headerBlock(header) {
  const lines = ["# Mount benchmark", ""];
  const add = (label, value) => {
    if (value !== undefined && value !== null) lines.push(`- ${label}: ${typeof value === "string" ? value : JSON.stringify(value)}`);
  };
  const machine = header.machine ?? {};
  add("Commit", header.commit);
  const machineParts = [
    machine.instance_type,
    machine.cpu_model,
    machine.vcpus != null && `${machine.vcpus} vCPU`,
    machine.ram_gb != null && `${machine.ram_gb} GB RAM`,
  ].filter(Boolean);
  add("Machine", machineParts.length ? machineParts.join(", ") : null);
  add("OS", header.os);
  add("Kernel", header.kernel);
  add("Mount backend", header.mount_backend);
  add("Postgres profile", header.postgres?.profile);
  add("Postgres settings", header.postgres?.settings);
  add("Database role", header.database_role);
  add("Auth mode", header.auth_mode);
  add("S3", header.s3);
  add("Server overrides", header.server_overrides);
  add("Mount overrides", header.mount_overrides);
  add("Fixtures", header.fixtures);
  add("npm flags", header.npm_flags);
  add("BENCH_*", header.bench_env);
  return lines;
}

function scenarioTable(scenario, steps) {
  const lines = [`## ${scenario}`, "", "| Step | Local disk | Mount | Slower | Mount requests |", "|---|---|---|---|---|"];
  for (const name of STEPS[scenario]) {
    const local = find(steps, scenario, name, "local");
    const mount = find(steps, scenario, name, "mount");
    const slower = isUsable(local) && isUsable(mount) ? formatRatio(ratioOf(local.seconds, mount.seconds)) : NO_VALUE;
    lines.push(`| ${name} | ${formatTime(local)} | ${formatTime(mount)} | ${slower} | ${formatRequests(mount?.requests)} |`);
  }
  return [...lines, ""];
}

export function buildReport(header, steps, { gate }) {
  const lines = headerBlock(header);
  lines.push("");
  for (const scenario of Object.keys(STEPS)) {
    if (steps.some((s) => s.scenario === scenario)) lines.push(...scenarioTable(scenario, steps));
  }
  if (steps.some((s) => s.step === FLOORED_STEP && s.place === "local" && s.caches_dropped === false)) {
    lines.push("Note: caches could not be dropped, so the local cold grep ran warm and its ratio overstates the mount's slowdown.", "");
  }
  const unsettled = steps.filter((s) => s.settled === false).map((s) => `${s.scenario} / ${s.step} (${s.place})`);
  if (unsettled.length) {
    lines.push(
      `Note: the request counts of ${unsettled.join(", ")} did not settle within the suite's wait; requests that came later are counted in the next step.`,
      "",
    );
  }

  lines.push("## Gate", "", "| Step | Local disk | Mount | Ratio | Limit | Verdict |", "|---|---|---|---|---|---|");
  const verdicts = Object.entries(GATES).map(([name, gateSpec]) => {
    const result = judge(name, gateSpec, steps);
    const ratio = result.ratio === undefined ? NO_VALUE : formatRatio(result.ratio);
    lines.push(`| ${name} | ${formatTime(result.local)} | ${formatTime(result.mount)} | ${ratio} | ${limitText(gateSpec, name)} | ${result.verdict} |`);
    return result.verdict;
  });
  const failing = verdicts.filter((v) => v !== "pass").length;

  const others = otherFailedSteps(steps);
  if (others.length) {
    lines.push("", "### Other failed or skipped steps", "", "| Scenario | Step | Place | Result |", "|---|---|---|---|");
    for (const { scenario, name, place, entry } of others) lines.push(`| ${scenario} | ${name} | ${place} | ${formatTime(entry)} |`);
  }

  const reasons = [];
  if (failing > 0) reasons.push(`${failing} of ${verdicts.length} gated steps did not pass`);
  if (others.length) reasons.push(`${others.length} other failed or skipped step(s)`);
  if (gate) {
    const problems = g1Problems(header);
    if (problems.length) reasons.push(`not a G1 configuration: ${problems.join("; ")}`);
  }
  lines.push("", reasons.length === 0 ? "Verdict: every gated step is within its limit and no step failed or was skipped." : `Verdict: ${reasons.join("; ")}.`);
  return { text: lines.join("\n") + "\n", exitCode: gate && reasons.length > 0 ? 1 : 0 };
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [headerPath, stepsPath] = process.argv.slice(2);
  try {
    const header = JSON.parse(readFileSync(headerPath, "utf8"));
    const steps = parseStepLog(readFileSync(stepsPath, "utf8"));
    const { text, exitCode } = buildReport(header, steps, { gate: process.env.BENCH_GATE === "1" });
    process.stdout.write(text);
    process.exitCode = exitCode;
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
