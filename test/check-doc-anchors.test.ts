import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

void test("documentation anchors resolve headings and fail for missing fragments", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "doc-anchors-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  execFileSync("git", ["init", "-q", dir]);
  writeFileSync(
    join(dir, "target.md"),
    '# Hello, World!\n\n## Repeat\n\n## Repeat\n\n<a id="manual"></a>\n',
  );
  const source = join(dir, "source.md");
  const valid =
    "[heading](target.md#hello-world) [duplicate](target.md#repeat-1) [id](target.md#manual)\n\n`[example](#missing)`\n";
  writeFileSync(source, valid);
  const check = () =>
    spawnSync(process.execPath, [resolve("scripts/check-doc-anchors.mjs")], {
      cwd: dir,
      encoding: "utf8",
    });
  assert.equal(check().status, 0);
  writeFileSync(source, `${valid}\n[broken](target.md#missing)\n`);
  const broken = check();
  assert.equal(broken.status, 1);
  assert.match(broken.stderr, /source\.md: missing anchor target\.md#missing/);
});
