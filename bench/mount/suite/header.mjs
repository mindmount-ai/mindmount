// Prints the run's header JSON from HEADER_* variables the driver sets: node header.mjs
import os from "node:os";
import { pathToFileURL } from "node:url";

const BYTES_PER_GB = 2 ** 30;
const SECRET_NAME = /SECRET|TOKEN|KEY/;
const SMOKE_KNOWLEDGE_FILES = "200";
const FULL_KNOWLEDGE_FILES = "5000";

const parseJson = (text, fallback) => (text === undefined || text === "" ? fallback : JSON.parse(text));

function effectiveBenchEnv(env) {
  const smoke = env.BENCH_SMOKE ?? "0";
  return {
    BENCH_PG_PROFILE: "production",
    BENCH_NPM_BIN_LINKS: "0",
    BENCH_SCENARIOS: "npm,git,grep",
    BENCH_KNOWLEDGE_FILES: smoke === "1" ? SMOKE_KNOWLEDGE_FILES : FULL_KNOWLEDGE_FILES,
    ...Object.fromEntries(Object.entries(env).filter(([name]) => name.startsWith("BENCH_") && !SECRET_NAME.test(name))),
    BENCH_SMOKE: smoke,
  };
}

export function buildHeader(env, osInfo) {
  const cpus = osInfo.cpus();
  return {
    commit: env.HEADER_COMMIT ?? null,
    machine: {
      instance_type: env.HEADER_INSTANCE_TYPE ?? null,
      cpu_model: env.HEADER_CPU_MODEL ?? cpus[0]?.model ?? null,
      vcpus: cpus.length,
      ram_gb: Math.round(osInfo.totalmem() / BYTES_PER_GB),
    },
    os: env.HEADER_OS ?? null,
    kernel: osInfo.release(),
    mount_backend: env.HEADER_MOUNT_BACKEND ?? null,
    postgres: { profile: env.HEADER_PG_PROFILE ?? null, settings: parseJson(env.HEADER_PG_SETTINGS, {}) },
    database_role: env.HEADER_DATABASE_ROLE ?? null,
    auth_mode: env.HEADER_AUTH_MODE ?? null,
    s3: parseJson(env.HEADER_S3, null),
    server_overrides: parseJson(env.HEADER_SERVER_OVERRIDES, {}),
    mount_overrides: parseJson(env.HEADER_MOUNT_OVERRIDES, {}),
    fixtures: parseJson(env.HEADER_FIXTURES, {}),
    npm_flags: parseJson(env.HEADER_NPM_FLAGS, []),
    bench_env: effectiveBenchEnv(env),
  };
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  console.log(JSON.stringify(buildHeader(process.env, os), null, 2));
}
