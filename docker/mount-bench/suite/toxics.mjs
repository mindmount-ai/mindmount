// The benchmark profiles: node toxics.mjs ADMIN_URL PROFILE sets a profile's toxics in toxiproxy,
// reads them back, prints them as JSON, and exits 1 if they are not exactly the profile's.
import { pathToFileURL } from "node:url";

const PROXIES = ["postgres", "s3", "api"];
const POSTGRES_MS = 1;
const S3_MS = 20;
const API_MS = 50;
const REQUEST_TIMEOUT_MS = 10_000;

// Latency in milliseconds per proxy. Every toxic is `latency`, `downstream`, no jitter.
export const PROFILES = {
  local: {},
  "cloud-like": { postgres: POSTGRES_MS, s3: S3_MS },
  "remote-mount": { postgres: POSTGRES_MS, s3: S3_MS, api: API_MS },
  "real-s3": { postgres: POSTGRES_MS },
};

const TOXIC_TYPE = "latency";
const TOXIC_STREAM = "downstream";
const toxicName = (proxy) => `${proxy}-latency`;

async function admin(adminUrl, method, path, body) {
  const response = await fetch(`${adminUrl}${path}`, {
    method,
    headers: body ? { "content-type": "application/json" } : undefined,
    body: body ? JSON.stringify(body) : undefined,
    signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS),
  });
  if (!response.ok) throw new Error(`${method} ${path}: HTTP ${response.status}`);
  return response.status === 204 ? null : response.json();
}

async function readBack(adminUrl) {
  const proxies = await admin(adminUrl, "GET", "/proxies");
  const read = {};
  for (const proxy of PROXIES) {
    if (!proxies[proxy]) throw new Error(`toxiproxy has no proxy named ${proxy}`);
    read[proxy] = (proxies[proxy].toxics ?? []).map((toxic) => ({
      name: toxic.name,
      type: toxic.type,
      stream: toxic.stream,
      latency: toxic.attributes?.latency,
      jitter: toxic.attributes?.jitter,
      toxicity: toxic.toxicity,
    }));
  }
  return read;
}

function expected(profile) {
  return Object.fromEntries(
    PROXIES.map((proxy) => [
      proxy,
      proxy in PROFILES[profile]
        ? [{ name: toxicName(proxy), type: TOXIC_TYPE, stream: TOXIC_STREAM, latency: PROFILES[profile][proxy], jitter: 0, toxicity: 1 }]
        : [],
    ]),
  );
}

// Removes every toxic of the three proxies, adds the profile's, and returns what toxiproxy holds
// afterwards as {proxy: [{type, stream, latency}]}. Throws when that is not exactly the profile's.
export async function applyProfile(adminUrl, profile) {
  if (!(profile in PROFILES)) throw new Error(`unknown profile ${profile}`);
  for (const [proxy, toxics] of Object.entries(await readBack(adminUrl))) {
    for (const toxic of toxics) {
      await admin(adminUrl, "DELETE", `/proxies/${proxy}/toxics/${toxic.name}`);
    }
  }
  for (const [proxy, latency] of Object.entries(PROFILES[profile])) {
    await admin(adminUrl, "POST", `/proxies/${proxy}/toxics`, {
      name: toxicName(proxy),
      type: TOXIC_TYPE,
      stream: TOXIC_STREAM,
      toxicity: 1,
      attributes: { latency, jitter: 0 },
    });
  }
  const read = await readBack(adminUrl);
  if (JSON.stringify(read) !== JSON.stringify(expected(profile))) {
    throw new Error(`toxiproxy holds ${JSON.stringify(read)}, not the ${profile} profile`);
  }
  return Object.fromEntries(
    PROXIES.map((proxy) => [proxy, read[proxy].map(({ type, stream, latency }) => ({ type, stream, latency }))]),
  );
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [adminUrl, profile] = process.argv.slice(2);
  if (!adminUrl || !profile) {
    console.error("usage: node toxics.mjs ADMIN_URL PROFILE");
    process.exit(2);
  }
  try {
    console.log(JSON.stringify(await applyProfile(adminUrl, profile)));
  } catch (error) {
    console.error(`toxics: ${error.cause?.code ?? error.message}`);
    process.exit(1);
  }
}
