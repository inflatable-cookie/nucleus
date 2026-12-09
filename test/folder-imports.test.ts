import { test } from "node:test";
import assert from "node:assert/strict";
import { importEdges } from "../scripts/check-folder-imports.mjs";

void test("parser includes type edges, reexports, dynamic imports and CommonJS without comment/string false positives", () => {
  assert.deepEqual(
    importEdges(
      "fixture.ts",
      `
    // import 'ignored';
    const text = "import 'also-ignored'";
    import type { A } from './types';
    export { value } from './value';
    import './side-effect';
    const a = import('./dynamic');
    const b = require('./common');
    type C = import('./type-expression').C;
  `,
    ),
    ["./types", "./value", "./side-effect", "./dynamic", "./common", "./type-expression"],
  );
});
