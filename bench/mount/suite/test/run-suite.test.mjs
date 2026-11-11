import test, { before, after } from "node:test";
import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { buildReport, parseStepLog, GATES } from "../report.mjs";

const suiteDir = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const fixturesSource = path.join(suiteDir, "..", "fixtures");
const runSuite = path.join(suiteDir, "run-suite.sh");
const TIMEOUT_EXIT_CODE = 124;
// The suite takes its after-snapshot once two reads 500 ms apart match. The fake counter
// therefore grows on every read except one that comes this long after the previous read.
const SETTLE_READ_GAP_MS = 450;

let scratch;
let fixtures;
let metrics;

// settles: false makes the counter grow on every read, so the counts never settle.
function startMetrics({ settles = true } = {}) {
  let count = 0;
  let last = 0;
  const server = http.createServer((request, response) => {
    const now = Date.now();
    if (!settles || now - last < SETTLE_READ_GAP_MS) count += 1;
    last = now;
    response.end(`# TYPE agent_fs_http_requests_total counter\nagent_fs_http_requests_total{method="GET",route="/v1/stat",status="200"} ${count}\n`);
  });
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => resolve({ url: `http://127.0.0.1:${server.address().port}/metrics`, server }));
  });
}

function writeScript(file, body) {
  writeFileSync(file, `#!/usr/bin/env bash\n${body}\n`);
  chmodSync(file, 0o755);
  return file;
}

function freshPlaces() {
  const root = mkdtempSync(path.join(scratch, "run-"));
  const mount = path.join(root, "mount");
  const local = path.join(root, "local");
  mkdirSync(mount);
  mkdirSync(local);
  return { root, mount, local, log: path.join(root, "steps.jsonl") };
}

function suiteEnv(places, extra = {}) {
  return {
    ...process.env,
    BENCH_MOUNT_DIR: places.mount,
    BENCH_LOCAL_DIR: places.local,
    BENCH_METRICS_URL: metrics.url,
    BENCH_FIXTURES_DIR: fixtures,
    BENCH_LOG: places.log,
    BENCH_REMOUNT_CMD: "true",
    BENCH_SMOKE: "1",
    ...extra,
  };
}

function run(env, options = {}) {
  return new Promise((resolve) => {
    const child = spawn("bash", [runSuite], { env, cwd: options.cwd ?? scratch });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => (stdout += chunk));
    child.stderr.on("data", (chunk) => (stderr += chunk));
    child.on("close", (code) => resolve({ code, stdout, stderr }));
  });
}

const readLog = (file) => (existsSync(file) ? parseStepLog(readFileSync(file, "utf8")) : []);
const entry = (steps, name, place) => steps.find((s) => s.step === name && s.place === place);

before(async () => {
  scratch = mkdtempSync(path.join(os.tmpdir(), "run-suite-test-"));
  fixtures = path.join(scratch, "fixtures");
  cpSync(path.join(fixturesSource, "npm"), path.join(fixtures, "npm"), { recursive: true });
  mkdirSync(path.join(fixtures, "npm-cache"));
  execFileSync("bash", [path.join(fixturesSource, "git", "fetch.sh"), "--smoke", path.join(fixtures, "git")], { stdio: "pipe" });
  metrics = await startMetrics();
});

after(() => {
  metrics?.server.close();
  if (scratch) rmSync(scratch, { recursive: true, force: true });
});

test("refuses a missing required variable", async () => {
  const places = freshPlaces();
  const env = suiteEnv(places);
  delete env.BENCH_LOG;
  const result = await run(env);
  assert.notEqual(result.code, 0);
  assert.match(result.stderr, /BENCH_LOG/);
});

test("refuses a non-empty mount folder", async () => {
  const places = freshPlaces();
  writeFileSync(path.join(places.mount, "leftover"), "x");
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "grep" }));
  assert.notEqual(result.code, 0);
  assert.match(result.stderr, /not empty/);
});

test("refuses an unreachable metrics endpoint", async () => {
  const places = freshPlaces();
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "grep", BENCH_METRICS_URL: "http://127.0.0.1:9/metrics" }));
  assert.notEqual(result.code, 0);
  assert.deepEqual(readLog(places.log), []);
});

test("unknown scenario refuses", async () => {
  const places = freshPlaces();
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "npm,foo" }));
  assert.notEqual(result.code, 0);
  assert.match(result.stderr, /foo/);
  assert.deepEqual(readLog(places.log), []);
});

test("grep scenario logs every step at both places", async () => {
  const places = freshPlaces();
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "grep", BENCH_KNOWLEDGE_FILES: "200" }));
  assert.equal(result.code, 0, result.stderr);
  const steps = readLog(places.log);
  assert.equal(steps.length, 8);
  for (const step of steps) {
    assert.equal(step.scenario, "grep");
    assert.equal(step.exit_code, 0, JSON.stringify(step));
    assert.equal(typeof step.seconds, "number");
    if (step.place === "mount") assert.notDeepEqual(step.requests, {}, JSON.stringify(step));
    else assert.deepEqual(step.requests, {});
    assert.equal(step.settled, undefined, JSON.stringify(step));
  }
  // Root may drop caches; this box's user cannot, so the value is false here.
  assert.equal(typeof entry(steps, "cold grep -r", "local").caches_dropped, "boolean");
  assert.equal(entry(steps, "cold grep -r", "mount").caches_dropped, undefined);
});

test("git scenario on a smoke repository", async () => {
  const places = freshPlaces();
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "git" }));
  assert.equal(result.code, 0, result.stderr);
  const steps = readLog(places.log);
  for (const place of ["local", "mount"]) {
    for (const name of ["git clone", "git status", "git checkout", "rm -rf the clone"]) {
      assert.equal(entry(steps, name, place)?.exit_code, 0, `${name} (${place}): ${result.stderr}`);
    }
  }
});

test("an empty clone fails the clone step", async () => {
  const places = freshPlaces();
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "git", BENCH_GIT_REF: "smoke-empty" }));
  assert.equal(result.code, 0, result.stderr);
  const steps = readLog(places.log);
  for (const place of ["local", "mount"]) {
    assert.equal(entry(steps, "git clone", place).exit_code, 1);
    assert.equal(entry(steps, "git status", place).skipped, true);
  }
});

test("a mount step whose counts never settle is logged settled false", async () => {
  const places = freshPlaces();
  const growing = await startMetrics({ settles: false });
  try {
    // The empty clone fails at once, so only one mount step waits out the settle limit.
    const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "git", BENCH_GIT_REF: "smoke-empty", BENCH_METRICS_URL: growing.url }));
    assert.equal(result.code, 0, result.stderr);
    const steps = readLog(places.log);
    assert.equal(entry(steps, "git clone", "mount").settled, false);
    assert.equal(entry(steps, "git clone", "local").settled, undefined);
  } finally {
    growing.server.close();
  }
});

test("a clone without exactly one pack fails the clone step", async () => {
  const places = freshPlaces();
  // A post-checkout hook, which git runs at the end of a clone, adds a second pack file.
  const hooks = path.join(places.root, "hooks");
  mkdirSync(hooks);
  writeScript(path.join(hooks, "post-checkout"), ": > .git/objects/pack/pack-extra.pack");
  const result = await run(
    suiteEnv(places, {
      BENCH_SCENARIOS: "git",
      GIT_CONFIG_COUNT: "1",
      GIT_CONFIG_KEY_0: "core.hooksPath",
      GIT_CONFIG_VALUE_0: hooks,
    }),
  );
  assert.equal(result.code, 0, result.stderr);
  assert.match(result.stderr, /2 pack files/);
  const steps = readLog(places.log);
  for (const place of ["local", "mount"]) {
    assert.equal(entry(steps, "git clone", place).exit_code, 1);
    assert.equal(entry(steps, "git status", place).skipped, true);
  }
});

test("a failed step skips the rest of its scenario at that place", async () => {
  const places = freshPlaces();
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "git", BENCH_GIT_REF2: "does-not-exist" }));
  assert.equal(result.code, 0, result.stderr);
  const steps = readLog(places.log);
  for (const place of ["local", "mount"]) {
    assert.equal(entry(steps, "git clone", place).exit_code, 0);
    assert.notEqual(entry(steps, "git checkout", place).exit_code, 0);
    assert.equal(entry(steps, "rm -rf the clone", place).skipped, true);
  }
});

const TIMED_NPM_FLAGS = ["--offline", "--no-audit", "--no-fund", "--ignore-scripts", "--loglevel=error"];

async function npmCalls(binLinks) {
  const places = freshPlaces();
  const bin = path.join(places.root, "bin");
  mkdirSync(bin);
  const callLog = path.join(places.root, "npm-calls");
  writeScript(path.join(bin, "npm"), `printf '%s\\n' "$*" >> ${JSON.stringify(callLog)}\nmkdir -p node_modules/pkg && echo x > node_modules/pkg/index.js`);
  const extra = { BENCH_SCENARIOS: "npm", PATH: `${bin}:${process.env.PATH}` };
  if (binLinks !== undefined) extra.BENCH_NPM_BIN_LINKS = binLinks;
  const result = await run(suiteEnv(places, extra));
  assert.equal(result.code, 0, result.stderr);
  for (const step of readLog(places.log)) assert.equal(step.exit_code, 0, JSON.stringify(step));
  return readFileSync(callLog, "utf8").trim().split("\n").map((line) => line.split(" "));
}

test("npm calls carry the timed flags", async () => {
  for (const binLinks of [undefined, "0", "1"]) {
    const calls = await npmCalls(binLinks);
    // One untimed source-tree install, then npm ci and two installs at each place.
    assert.equal(calls.length, 7, `BENCH_NPM_BIN_LINKS=${binLinks}`);
    for (const args of calls) {
      for (const flag of TIMED_NPM_FLAGS) assert.ok(args.includes(flag), `${flag} missing in ${args.join(" ")}`);
      assert.equal(args.includes("--no-bin-links"), binLinks !== "1", `BENCH_NPM_BIN_LINKS=${binLinks}: ${args.join(" ")}`);
    }
  }
});

test("the remount runs outside the mount", async () => {
  const places = freshPlaces();
  const remount = writeScript(
    path.join(places.root, "remount.sh"),
    `case "$PWD/" in "$BENCH_MOUNT_DIR"/*) echo "remount ran in $PWD" >&2; exit 1 ;; esac`,
  );
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "grep", BENCH_REMOUNT_CMD: remount }), { cwd: places.mount });
  assert.equal(result.code, 0, result.stderr);
  assert.equal(entry(readLog(places.log), "cold grep -r", "mount").exit_code, 0, result.stderr);
});

test("a failed remount fails the cold step", async () => {
  const places = freshPlaces();
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "grep", BENCH_REMOUNT_CMD: "exit 3" }));
  assert.equal(result.code, 0, result.stderr);
  const steps = readLog(places.log);
  assert.equal(entry(steps, "cold grep -r", "mount").exit_code, 3);
  assert.equal(entry(steps, "warm grep -r", "mount").skipped, true);
  assert.equal(entry(steps, "warm grep -r", "local").exit_code, 0);
});

test("a hung step is failed by the watchdog", async () => {
  const places = freshPlaces();
  const bin = path.join(places.root, "bin");
  mkdirSync(bin);
  const pids = path.join(places.root, "grep-pids");
  writeScript(path.join(bin, "grep"), `echo $$ >> ${JSON.stringify(pids)}\nexec sleep 5`);
  const started = Date.now();
  const result = await run(
    suiteEnv(places, { BENCH_SCENARIOS: "grep", BENCH_STEP_LIMIT_SECONDS: "1", PATH: `${bin}:${process.env.PATH}` }),
  );
  assert.equal(result.code, 0, result.stderr);
  assert.ok(Date.now() - started < 8000, "the watchdog did not stop the hung steps");
  const steps = readLog(places.log);
  for (const place of ["local", "mount"]) {
    assert.equal(entry(steps, "cold grep -r", place).exit_code, TIMEOUT_EXIT_CODE);
    for (const name of ["warm grep -r", "find -type f", "ls -lR"]) assert.equal(entry(steps, name, place).skipped, true);
  }
  for (const pid of readFileSync(pids, "utf8").trim().split("\n").map(Number)) {
    assert.throws(() => process.kill(pid, 0), { code: "ESRCH" }, `hung process ${pid} is still running`);
  }
});

test("suite step names match the report", async () => {
  const places = freshPlaces();
  const result = await run(suiteEnv(places, { BENCH_SCENARIOS: "git,grep" }));
  assert.equal(result.code, 0, result.stderr);
  const { text } = buildReport({}, readLog(places.log), { gate: true });
  const gateTable = text.slice(text.indexOf("## Gate"));
  for (const [name, { scenario }] of Object.entries(GATES)) {
    if (scenario !== "git" && scenario !== "grep") continue;
    const row = gateTable.split("\n").find((line) => line.startsWith(`| ${name} |`));
    assert.ok(row, `no gate row for ${name}`);
    assert.doesNotMatch(row, /\| missing \|$/, row);
  }
});
