import test from "node:test";
import assert from "node:assert/strict";
import { buildHeader } from "../header.mjs";

const os = { cpus: () => [{ model: "m" }, { model: "m" }], totalmem: () => 8 * 2 ** 30, release: () => "6.1.0" };

test("postgres settings come from HEADER_PG_SETTINGS", () => {
  const header = buildHeader({ HEADER_PG_PROFILE: "production", HEADER_PG_SETTINGS: '{"shared_buffers":"1GB"}' }, os);
  assert.deepEqual(header.postgres, { profile: "production", settings: { shared_buffers: "1GB" } });
});

test("bench_env drops secrets and keeps BENCH_SCENARIOS", () => {
  const header = buildHeader({ BENCH_S3_SECRET_X: "s", BENCH_API_TOKEN: "t", BENCH_SOME_KEY: "k", BENCH_SCENARIOS: "npm" }, os);
  assert.equal(header.bench_env.BENCH_S3_SECRET_X, undefined);
  assert.equal(header.bench_env.BENCH_API_TOKEN, undefined);
  assert.equal(header.bench_env.BENCH_SOME_KEY, undefined);
  assert.equal(header.bench_env.BENCH_SCENARIOS, "npm");
});

test("machine and kernel come from the os module; effective defaults are recorded", () => {
  const header = buildHeader({}, os);
  assert.equal(header.machine.vcpus, 2);
  assert.equal(header.machine.ram_gb, 8);
  assert.equal(header.kernel, "6.1.0");
  assert.equal(header.bench_env.BENCH_PG_PROFILE, "production");
  assert.equal(header.bench_env.BENCH_NPM_BIN_LINKS, "0");
  assert.equal(header.bench_env.BENCH_SCENARIOS, "npm,git,grep");
  assert.equal(header.bench_env.BENCH_KNOWLEDGE_FILES, "5000");
});

test("smoke defaults the knowledge folder to 200 files", () => {
  assert.equal(buildHeader({ BENCH_SMOKE: "1" }, os).bench_env.BENCH_KNOWLEDGE_FILES, "200");
});

test("the database role and auth mode come from HEADER_DATABASE_ROLE and HEADER_AUTH_MODE", () => {
  const header = buildHeader({ HEADER_DATABASE_ROLE: "postgres (table owner)", HEADER_AUTH_MODE: "none" }, os);
  assert.equal(header.database_role, "postgres (table owner)");
  assert.equal(header.auth_mode, "none");
});

test("git fixture overrides are recorded in bench_env", () => {
  const header = buildHeader({ BENCH_GIT_URL: "https://example.com/r.git", BENCH_GIT_REF: "a", BENCH_GIT_REF2: "b" }, os);
  assert.equal(header.bench_env.BENCH_GIT_URL, "https://example.com/r.git");
  assert.equal(header.bench_env.BENCH_GIT_REF, "a");
  assert.equal(header.bench_env.BENCH_GIT_REF2, "b");
});
