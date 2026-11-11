import test from "node:test";
import assert from "node:assert/strict";
import { parseRequestCounts } from "../metrics.mjs";

test("sums every status of one METHOD route and ignores other lines", () => {
  const text = [
    "# HELP agent_fs_http_requests_total Requests served",
    "# TYPE agent_fs_http_requests_total counter",
    'agent_fs_http_requests_total{method="PUT",route="/v1/files/{*path}",status="200"} 3',
    'agent_fs_http_requests_total{method="PUT",route="/v1/files/{*path}",status="201"} 4',
    'agent_fs_http_request_duration_seconds_count{method="PUT",route="/v1/files/{*path}"} 99',
    "",
  ].join("\n");
  assert.deepEqual(parseRequestCounts(text), { "PUT /v1/files/{*path}": 7 });

test("a trailing timestamp does not change the value; series without method or route are skipped", () => {
  const text = [
    'agent_fs_http_requests_total{method="GET",route="/v1/stat",status="200"} 5 1700000000000',
    'agent_fs_http_requests_total{status="200"} 9',
    'agent_fs_http_requests_total{method="GET",status="200"} 9',
  ].join("\n");
  assert.deepEqual(parseRequestCounts(text), { "GET /v1/stat": 5 });
});
});
