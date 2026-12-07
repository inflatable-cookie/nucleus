import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { importEdges } from "../scripts/check-folder-imports.mjs";
import {
  checkHostEnvironment,
  hostEnvironmentNames,
} from "../scripts/check-host-environment.mjs";

const root = fileURLToPath(new URL("../", import.meta.url));
test("parser includes type edges, reexports, dynamic imports and CommonJS without comment/string false positives", () => {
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
    [
      "./types",
      "./value",
      "./side-effect",
      "./dynamic",
      "./common",
      "./type-expression",
    ],
  );
});

test("production host environment follows the published rules", () => {
  assert.deepEqual(checkHostEnvironment(root), []);
});

test("host environment gate rejects planted core literals and confines each host vocabulary", () => {
  const fixture = mkdtempSync(join(tmpdir(), "host-environment-"));
  mkdirSync(join(fixture, "core"));
  writeFileSync(
    join(fixture, "core", "planted.ts"),
    "export const planted = 'PASEO_PLANTED';",
  );
  assert.deepEqual(checkHostEnvironment(fixture), [
    "core/planted.ts: host environment PASEO_PLANTED belongs in its host integration (1 occurrences)",
  ]);
  assert.deepEqual(
    hostEnvironmentNames(
      "hosts/paseo/environment.mjs",
      "const id = process.env.PASEO_AGENT_ID;",
    ),
    [],
  );
  assert.deepEqual(
    hostEnvironmentNames(
      "hosts/t3code/environment.mjs",
      "const id = process.env.T3_THREAD_ID;",
    ),
    [],
  );
  assert.deepEqual(
    hostEnvironmentNames(
      "hosts/paseo/environment.mjs",
      "const id = process.env.T3_THREAD_ID;",
    ),
    ["T3_THREAD_ID"],
  );
  assert.deepEqual(
    hostEnvironmentNames(
      "core/constants.ts",
      "const MAX_HOST_CALL_LIMIT = 4; const value = MAX_HOST_CALL_LIMIT;",
    ),
    [],
  );
  assert.deepEqual(
    hostEnvironmentNames(
      "core/escaped.ts",
      String.raw`const key = 'PASEO_\u0041GENT_ID';`,
    ),
    ["PASEO_AGENT_ID"],
  );
  assert.deepEqual(
    hostEnvironmentNames(
      "core/env.ts",
      '// PASEO_AGENT_ID must stay in its host\nconst x = { PASEO_HOME: "x" };',
    ),
    ["PASEO_AGENT_ID", "PASEO_HOME"],
  );
});
