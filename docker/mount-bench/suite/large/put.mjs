// node put.mjs API_URL SERVER_PATH FILE: uploads FILE to the server (open mode, as the tenant's
// root) without going through the mount, streamed with its length. Exits 1 on any answer but 2xx.
import { createReadStream, statSync } from "node:fs";
import { Readable } from "node:stream";

const [apiUrl, serverPath, file] = process.argv.slice(2);
const response = await fetch(`${apiUrl}/v1/files${serverPath}`, {
  method: "PUT",
  headers: { "content-length": String(statSync(file).size) },
  body: Readable.toWeb(createReadStream(file)),
  duplex: "half",
});
if (!response.ok) {
  console.error(`PUT ${serverPath} answered ${response.status}: ${await response.text()}`);
  process.exit(1);
}
