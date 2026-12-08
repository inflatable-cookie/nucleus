import { test } from "node:test";
import assert from "node:assert/strict";
import { compareDebt, countDiagnostics } from "../scripts/lint-debt.mjs";

void test("lint debt counts each rule in each file and detects new and resolved findings", () => {
  const baseline = { "client/a.ts:rule": 2, "test/b.ts:rule": 1 };
  const counts = countDiagnostics([
    { filename: "client/a.ts", code: "rule", message: "finding" },
    { filename: "test/b.ts", code: "rule", message: "finding" },
    { filename: "test/c.ts", code: "rule", message: "finding" },
  ]);
  assert.deepEqual(compareDebt(baseline, counts), {
    increased: [{ key: "test/c.ts:rule", before: 0, after: 1 }],
    reduced: [{ key: "client/a.ts:rule", before: 2, after: 1 }],
  });
  assert.deepEqual(compareDebt(counts, counts), { increased: [], reduced: [] });
});
