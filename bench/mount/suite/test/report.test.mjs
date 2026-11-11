import test from "node:test";
import assert from "node:assert/strict";
import { buildReport, g1Problems, parseStepLog, GATES, GREP_GATE_FLOOR_SECONDS } from "../report.mjs";
import { incompleteSteps } from "../check-complete.mjs";
import { STEPS } from "../steps.mjs";

// A header with the G1 configuration, as run.sh writes it for a full run with plain npm.
const G1_HEADER = {
  postgres: { profile: "production", settings: {} },
  npm_flags: ["--offline", "--no-audit", "--no-fund", "--ignore-scripts", "--loglevel=error"],
  bench_env: { BENCH_PG_PROFILE: "production", BENCH_NPM_BIN_LINKS: "1", BENCH_SCENARIOS: "npm,git,grep", BENCH_KNOWLEDGE_FILES: "5000", BENCH_SMOKE: "0" },
};
const withEnv = (env) => ({ ...G1_HEADER, bench_env: { ...G1_HEADER.bench_env, ...env } });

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
  const pass = buildReport(G1_HEADER, replace(allSteps(), "npm ci", pair("npm", "npm ci", 5, 24)), { gate: true });
  assert.equal(pass.exitCode, 0);
  assert.match(pass.text, /4\.8×/);
  const miss = buildReport(G1_HEADER, replace(allSteps(), "npm ci", pair("npm", "npm ci", 5, 26)), { gate: true });
  assert.equal(miss.exitCode, 1);
  assert.equal(verdictOf(miss.text, "npm ci"), "miss");
  assert.equal(buildReport(G1_HEADER, replace(allSteps(), "npm ci", pair("npm", "npm ci", 5, 26)), { gate: false }).exitCode, 0);
});

test("rm -rf node_modules has a 10x limit", () => {
  const steps = replace(allSteps(), "rm -rf node_modules", pair("npm", "rm -rf node_modules", 1, 9.9));
  assert.equal(buildReport(G1_HEADER, steps, { gate: true }).exitCode, 0);
});

test("cold grep passes under the floor and misses over it", () => {
  assert.equal(GREP_GATE_FLOOR_SECONDS, 1);
  const pass = buildReport(G1_HEADER, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0.05, 0.9)), { gate: true });
  assert.equal(pass.exitCode, 0);
  assert.match(pass.text, /max\(5×, 1 s\)/);
  const miss = buildReport(G1_HEADER, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0.05, 1.1)), { gate: true });
  assert.equal(miss.exitCode, 1);
});

test("failed mount and failed local gated steps are failed", () => {
  const mountFailed = replace(allSteps(), "git clone", [step("git", "git clone", "local", 1), step("git", "git clone", "mount", 1, { exit_code: 2 })]);
  const r = buildReport(G1_HEADER, mountFailed, { gate: true });
  assert.equal(r.exitCode, 1);
  assert.equal(verdictOf(r.text, "git clone"), "failed");
  const localFailed = replace(allSteps(), "git clone", [step("git", "git clone", "local", 1, { exit_code: 1 }), step("git", "git clone", "mount", 1)]);
  assert.equal(verdictOf(buildReport(G1_HEADER, localFailed, { gate: true }).text, "git clone"), "failed");
  assert.equal(buildReport(G1_HEADER, mountFailed, { gate: false }).exitCode, 0);
});

test("skipped and missing gated steps fail only in gate mode", () => {
  const skipped = replace(allSteps(), "git clone", [
    { scenario: "git", step: "git clone", place: "local", skipped: true },
    { scenario: "git", step: "git clone", place: "mount", skipped: true },
  ]);
  const s = buildReport(G1_HEADER, skipped, { gate: true });
  assert.equal(s.exitCode, 1);
  assert.equal(verdictOf(s.text, "git clone"), "skipped");
  assert.equal(buildReport(G1_HEADER, skipped, { gate: false }).exitCode, 0);

  const missing = allSteps().filter((x) => x.step !== "git clone");
  const m = buildReport(G1_HEADER, missing, { gate: true });
  assert.equal(m.exitCode, 1);
  assert.equal(verdictOf(m.text, "git clone"), "missing");
  assert.equal(buildReport(G1_HEADER, missing, { gate: false }).exitCode, 0);
});

test("a scenario left out entirely is missing in gate mode", () => {
  const steps = allSteps().filter((x) => x.scenario !== "grep");
  assert.equal(buildReport(G1_HEADER, steps, { gate: true }).exitCode, 1);
});

test("slow ungated steps never affect the exit code", () => {
  const steps = replace(allSteps(), "find node_modules", pair("npm", "find node_modules", 1, 100));
  const r = buildReport(G1_HEADER, steps, { gate: true });
  assert.equal(r.exitCode, 0);
  assert.match(r.text, /100×/);
});

test("zero local seconds shows infinity and misses unless the grep floor passes", () => {
  const ci = buildReport(G1_HEADER, replace(allSteps(), "npm ci", pair("npm", "npm ci", 0, 1)), { gate: true });
  assert.match(ci.text, /∞/);
  assert.equal(ci.exitCode, 1);
  const grep = buildReport(G1_HEADER, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0, 0.5)), { gate: true });
  assert.equal(grep.exitCode, 0);
});

test("tables, request cells and the caches note", () => {
  const steps = replace(allSteps(), "npm ci", [
    step("npm", "npm ci", "local", 5),
    step("npm", "npm ci", "mount", 24, { requests: { "PUT /v1/files/{*path}": 10145, "GET /v1/stat": 29983 } }),
  ]).map((s) => (s.step === "cold grep -r" && s.place === "local" ? { ...s, caches_dropped: false } : s));
  const { text } = buildReport(G1_HEADER, steps, { gate: false });
  assert.match(text, /\| Step \| Local disk \| Mount \| Slower \| Mount requests \|/);
  assert.ok(text.includes("40,128: 29,983 GET /v1/stat, 10,145 PUT /v1/files/{*path}"));
  assert.match(text, /\| Step \| Local disk \| Mount \| Ratio \| Limit \| Verdict \|/);
  assert.match(text, /local cold grep ran warm and its ratio overstates the mount's slowdown/);
});

test("only scenarios present get a table", () => {
  const { text } = buildReport(G1_HEADER, allSteps().filter((s) => s.scenario === "npm"), { gate: false });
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
  const r = buildReport(G1_HEADER, replace(allSteps(), "npm ci", pair("npm", "npm ci", 100, 504)), { gate: true });
  assert.equal(r.exitCode, 1);
  assert.equal(verdictOf(r.text, "npm ci"), "miss");
  assert.match(r.text, /\| npm ci \|[^\n]*5\.1×/);
});

test("cold grep uses 5x local when that is above the floor", () => {
  const pass = buildReport(G1_HEADER, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0.4, 1.9)), { gate: true });
  assert.equal(pass.exitCode, 0);
  const miss = buildReport(G1_HEADER, replace(allSteps(), "cold grep -r", pair("grep", "cold grep -r", 0.4, 2.1)), { gate: true });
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

test("a failed ungated step fails the gate and is listed under it", () => {
  const steps = replace(allSteps(), "git status", [step("git", "git status", "local", 1), step("git", "git status", "mount", 1, { exit_code: 1 })]);
  const gated = buildReport(G1_HEADER, steps, { gate: true });
  assert.equal(gated.exitCode, 1);
  assert.equal(verdictOf(gated.text, "git clone"), "pass");
  const others = gated.text.slice(gated.text.indexOf("### Other failed or skipped steps"));
  assert.match(others, /\| git \| git status \| mount \| failed \(exit 1\) \|/);
  assert.match(gated.text, /Verdict: 1 other failed or skipped step\(s\)\./);
  assert.equal(buildReport(G1_HEADER, steps, { gate: false }).exitCode, 0);
});

test("a skipped ungated step fails the gate", () => {
  const steps = replace(allSteps(), "ls -lR", [step("grep", "ls -lR", "local", 1), { scenario: "grep", step: "ls -lR", place: "mount", skipped: true }]);
  const r = buildReport(G1_HEADER, steps, { gate: true });
  assert.equal(r.exitCode, 1);
  assert.match(r.text, /\| grep \| ls -lR \| mount \| skipped \|/);
});

test("a clean G1 run passes and lists no other steps", () => {
  assert.deepEqual(g1Problems(G1_HEADER), []);
  const r = buildReport(G1_HEADER, allSteps(), { gate: true });
  assert.equal(r.exitCode, 0);
  assert.doesNotMatch(r.text, /Other failed or skipped steps/);
  assert.match(r.text, /Verdict: every gated step is within its limit and no step failed or was skipped\./);
});

test("gate mode refuses a header that is not a G1 configuration", () => {
  const cases = [
    [{ ...G1_HEADER, postgres: { profile: "default", settings: {} } }, /the Postgres profile is default, not production/],
    [withEnv({ BENCH_SMOKE: "1" }), /BENCH_SMOKE is 1, not 0/],
    [{ ...G1_HEADER, npm_flags: [...G1_HEADER.npm_flags, "--no-bin-links"] }, /npm ran with --no-bin-links/],
    [withEnv({ BENCH_GIT_URL: "https://example.com/r.git" }), /BENCH_GIT_URL overrides the pinned git fixture/],
    [withEnv({ BENCH_GIT_REF: "v1" }), /BENCH_GIT_REF overrides the pinned git fixture/],
    [withEnv({ BENCH_GIT_REF2: "v2" }), /BENCH_GIT_REF2 overrides the pinned git fixture/],
    [withEnv({ BENCH_KNOWLEDGE_FILES: "200" }), /BENCH_KNOWLEDGE_FILES is 200, not 5000/],
    [{}, /the Postgres profile is not recorded/],
  ];
  for (const [header, reason] of cases) {
    const gated = buildReport(header, allSteps(), { gate: true });
    assert.equal(gated.exitCode, 1, String(reason));
    assert.match(gated.text, /Verdict: not a G1 configuration: /);
    assert.match(gated.text, reason);
    const ungated = buildReport(header, allSteps(), { gate: false });
    assert.equal(ungated.exitCode, 0, String(reason));
    assert.doesNotMatch(ungated.text, /not a G1 configuration/);
  }
});

test("the header block prints the database role and auth mode", () => {
  const { text } = buildReport({ database_role: "postgres (table owner; row-level security bypassed)", auth_mode: "none" }, [], { gate: false });
  assert.match(text, /- Database role: postgres \(table owner; row-level security bypassed\)/);
  assert.match(text, /- Auth mode: none/);
});

test("steps whose request counts did not settle get a note", () => {
  const steps = allSteps().map((s) => (s.step === "npm ci" && s.place === "mount" ? { ...s, settled: false } : s));
  assert.match(buildReport(G1_HEADER, steps, { gate: false }).text, /request counts of npm \/ npm ci \(mount\) did not settle/);
  assert.doesNotMatch(buildReport(G1_HEADER, allSteps(), { gate: false }).text, /did not settle/);
});
