import { test } from "node:test";
import { strict as assert } from "node:assert";
import { checkout, quote } from "./orders";
test("rounding", () => {
  assert.equal(checkout(101), 86);
});

test("promotion", () => {
  assert.equal(quote(200), 180);
});
