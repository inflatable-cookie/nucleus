import { test } from "node:test";
import assert from "node:assert/strict";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";

const repository = fileURLToPath(new URL("../", import.meta.url));

// `effigy check` typechecks the compile roots. A `.mts` file outside them is
// checked only when some `.ts` file imports it, so the root config must name it.
void test("tsconfig compile roots include .mts sources", () => {
  const read = ts.readConfigFile(resolve(repository, "tsconfig.json"), ts.sys.readFile);
  assert.equal(read.error, undefined);
  const parsed = ts.parseJsonConfigFileContent(read.config, ts.sys, repository);
  const roots = new Set(parsed.fileNames.map((path) => resolve(path)));
  assert.ok(
    roots.has(resolve(repository, "oxlint.config.mts")),
    "oxlint.config.mts is outside the tsconfig compile roots",
  );
});
