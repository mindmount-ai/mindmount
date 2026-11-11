import test from "node:test";
import assert from "node:assert/strict";
import { delta } from "../delta.mjs";

test("leaves out series that did not grow", () => {
  assert.deepEqual(delta({ "GET /a": 5, "GET /b": 2 }, { "GET /a": 5, "GET /b": 9 }), { "GET /b": 7 });
});

test("counts a key absent before from zero", () => {
  assert.deepEqual(delta({}, { "GET /new": 3 }), { "GET /new": 3 });
});
