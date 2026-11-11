import test from "node:test";
import assert from "node:assert/strict";
import { buildReport, parseStepLog, GATES, GREP_GATE_FLOOR_SECONDS } from "../report.mjs";
import { incompleteSteps } from "../check-complete.mjs";
import { STEPS } from "../steps.mjs";

const step = (scenario, name, place, seconds, extra = {}) => ({
  scenario, step: name, place, seconds, exit_code: 0, requests: place === "mount" ? {} : undefined, ...extra,
});
const pair = (scenario, name, local, mount, extra = {}) => [
  step(scenario, name, "local", local),
  step(scenario, name, "mount", mount, extra),
];
const allSteps = () =>
  Object.entries(STEPS).flatMap(([scenario, names]) => names.flatMap((n) => pair(scenario, n, 1, 1)));
const replace = (steps, name, lines) => [...steps.filter((s) => s.step !== name), ...lines];
const verdictOf = (text, name) => {
  const row = text.split("\n").find((l) => l.startsWith(`| ${name} |`) && l.includes("×") && /\| (pass|miss|failed|skipped|missing) \|$/.test(l));
  return row?.match(/\| (\w+) \|$/)?.[1];
};

test("npm ci passes at 4.8x and misses at 5.2x", () => {
  const pass = buildReport({}, replace(allSteps(), "npm ci", pair("npm", "npm ci", 5, 24)), { gate: true });
  assert.equal(pass.exitCode, 0);
  assert.match(pass.text, /4\.8×/);
  const miss = buildReport({}, replace(allSteps(), "npm ci", pair("npm", "npm ci", 5, 26)), { gate: true });
  assert.equal(miss.exitCode, 1);
  assert.equal(verdictOf(miss.text, "npm ci"), "miss");
  assert.equal(buildReport({}, replace(allSteps(), "npm ci", pair("npm", "npm ci", 5, 26)), { gate: false }).exitCode, 0);
});

test("rm -rf node_modules has a 10x limit", () => {
  const steps = replace(allSteps(), "rm -rf node_modules", pair("npm", "rm -rf node_modules", 1, 9.9));
  assert.equal(buildReport({}, steps, { gate: true }).exitCode, 0);
});

test("cold grep passes under the floor and misses over it", () => {
  assert.equal(GREP_GATE_FLOOR_SECONDS, 1);
  const pass = buildReport({}, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0.05, 0.9)), { gate: true });
  assert.equal(pass.exitCode, 0);
  assert.match(pass.text, /max\(5×, 1 s\)/);
  const miss = buildReport({}, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0.05, 1.1)), { gate: true });
  assert.equal(miss.exitCode, 1);
});

test("failed mount and failed local gated steps are failed", () => {
  const mountFailed = replace(allSteps(), "git clone", [step("git", "git clone", "local", 1), step("git", "git clone", "mount", 1, { exit_code: 2 })]);
  const r = buildReport({}, mountFailed, { gate: true });
  assert.equal(r.exitCode, 1);
  assert.equal(verdictOf(r.text, "git clone"), "failed");
  const localFailed = replace(allSteps(), "git clone", [step("git", "git clone", "local", 1, { exit_code: 1 }), step("git", "git clone", "mount", 1)]);
  assert.equal(verdictOf(buildReport({}, localFailed, { gate: true }).text, "git clone"), "failed");
  assert.equal(buildReport({}, mountFailed, { gate: false }).exitCode, 0);
});

test("skipped and missing gated steps fail only in gate mode", () => {
  const skipped = replace(allSteps(), "git clone", [
    { scenario: "git", step: "git clone", place: "local", skipped: true },
    { scenario: "git", step: "git clone", place: "mount", skipped: true },
  ]);
  const s = buildReport({}, skipped, { gate: true });
  assert.equal(s.exitCode, 1);
  assert.equal(verdictOf(s.text, "git clone"), "skipped");
  assert.equal(buildReport({}, skipped, { gate: false }).exitCode, 0);

  const missing = allSteps().filter((x) => x.step !== "git clone");
  const m = buildReport({}, missing, { gate: true });
  assert.equal(m.exitCode, 1);
  assert.equal(verdictOf(m.text, "git clone"), "missing");
  assert.equal(buildReport({}, missing, { gate: false }).exitCode, 0);
});

test("a scenario left out entirely is missing in gate mode", () => {
  const steps = allSteps().filter((x) => x.scenario !== "grep");
  assert.equal(buildReport({}, steps, { gate: true }).exitCode, 1);
});

test("ungated steps never affect the exit code", () => {
  const steps = replace(allSteps(), "find node_modules", pair("npm", "find node_modules", 1, 100));
  const r = buildReport({}, steps, { gate: true });
  assert.equal(r.exitCode, 0);
  assert.match(r.text, /100×/);
});

test("zero local seconds shows infinity and misses unless the grep floor passes", () => {
  const ci = buildReport({}, replace(allSteps(), "npm ci", pair("npm", "npm ci", 0, 1)), { gate: true });
  assert.match(ci.text, /∞/);
  assert.equal(ci.exitCode, 1);
  const grep = buildReport({}, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0, 0.5)), { gate: true });
  assert.equal(grep.exitCode, 0);
});

test("tables, request cells and the caches note", () => {
  const steps = replace(allSteps(), "npm ci", [
    step("npm", "npm ci", "local", 5),
    step("npm", "npm ci", "mount", 24, { requests: { "PUT /v1/files/{*path}": 10145, "GET /v1/stat": 29983 } }),
  ]).map((s) => (s.step === "cold grep -r" && s.place === "local" ? { ...s, caches_dropped: false } : s));
  const { text } = buildReport({}, steps, { gate: false });
  assert.match(text, /\| Step \| Local disk \| Mount \| Slower \| Mount requests \|/);
  assert.ok(text.includes("40,128: 29,983 GET /v1/stat, 10,145 PUT /v1/files/{*path}"));
  assert.match(text, /\| Step \| Local disk \| Mount \| Ratio \| Limit \| Verdict \|/);
  assert.match(text, /local cold grep ran warm/);
});

test("only scenarios present get a table", () => {
  const { text } = buildReport({}, allSteps().filter((s) => s.scenario === "npm"), { gate: false });
  assert.match(text, /## npm/);
  assert.doesNotMatch(text, /## git/);
});

test("a truncated last line names its line number", () => {
  const text = '{"a":1}\n{"b":2}\n{"c":';
  assert.throws(() => parseStepLog(text), /line 3/);
});

test("parseStepLog reads one object per line", () => {
  assert.deepEqual(parseStepLog('{"a":1}\n\n{"b":2}\n'), [{ a: 1 }, { b: 2 }]);
});

test("incompleteSteps lists failed, skipped and missing steps", () => {
  assert.deepEqual(incompleteSteps(allSteps(), ["npm", "git", "grep"]), []);
  const failed = replace(allSteps(), "git status", [step("git", "git status", "local", 1), step("git", "git status", "mount", 1, { exit_code: 1 })]);
  assert.equal(incompleteSteps(failed, ["git"]).length, 1);
  const skipped = replace(allSteps(), "git status", [
    step("git", "git status", "local", 1),
    { scenario: "git", step: "git status", place: "mount", skipped: true },
  ]);
  assert.equal(incompleteSteps(skipped, ["git"]).length, 1);
  assert.equal(incompleteSteps(allSteps().filter((s) => s.step !== "ls -lR"), ["grep"]).length, 2);
  assert.deepEqual(incompleteSteps(allSteps().filter((s) => s.scenario === "npm"), ["npm"]), []);
});

test("every gate names a step of its own scenario", () => {
  for (const [name, { scenario }] of Object.entries(GATES)) assert.ok(STEPS[scenario].includes(name), name);
});

test("a miss never displays as at or under the limit", () => {
  const r = buildReport({}, replace(allSteps(), "npm ci", pair("npm", "npm ci", 100, 504)), { gate: true });
  assert.equal(r.exitCode, 1);
  assert.equal(verdictOf(r.text, "npm ci"), "miss");
  assert.match(r.text, /\| npm ci \|[^\n]*5\.1×/);
});

test("cold grep uses 5x local when that is above the floor", () => {
  const pass = buildReport({}, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0.4, 1.9)), { gate: true });
  assert.equal(pass.exitCode, 0);
  const miss = buildReport({}, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0.4, 2.1)), { gate: true });
  assert.equal(miss.exitCode, 1);
});

test("parseStepLog rejects JSON that is not an object", () => {
  for (const bad of ["null", "5", "[1]"]) assert.throws(() => parseStepLog(`{"a":1}\n${bad}\n`), /line 2/);
});

test("a partial machine object prints no null or undefined", () => {
  const { text } = buildReport({ machine: { vcpus: 4 } }, [], { gate: false });
  assert.match(text, /Machine: 4 vCPU/);
  assert.doesNotMatch(text, /null|undefined/);
});

test("incompleteSteps throws on an unknown scenario", () => {
  assert.throws(() => incompleteSteps([], ["nmp"]), /nmp/);
});
