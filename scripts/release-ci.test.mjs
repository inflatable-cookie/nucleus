import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";

const source = "a".repeat(40);
const candidate = "b".repeat(40);
const script = resolve("scripts/release-ci.mjs");
void test("CI gate requires exactly one successful run for the source commit", (t) => {
  const dir = mkdtempSync(join(process.env.NUCLEUS_SCRATCH_ROOT || tmpdir(), "release-ci-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const git = join(dir, "git");
  const gh = join(dir, "gh");
  writeFileSync(git, `#!/bin/sh\nprintf '%s\\n' '${source}'\n`);
  writeFileSync(gh, '#!/bin/sh\nprintf "%s\\n" "$CI_RESPONSE"\n');
  chmodSync(git, 0o755);
  chmodSync(gh, 0o755);
  const run = {
    head_sha: source,
    event: "workflow_dispatch",
    status: "completed",
    conclusion: "success",
    html_url: "https://example.test/ci",
  };
  for (const [runs, passes] of [
    [[], false],
    [[run, run], false],
    [[{ ...run, conclusion: "failure" }], false],
    [[{ ...run, head_sha: candidate }], false],
    [[run], true],
  ]) {
    const env = {
      ...process.env,
      PATH: `${dir}:${process.env.PATH}`,
      EFFIGY_RELEASE_COMMIT: candidate,
      CI_RESPONSE: JSON.stringify([{ workflow_runs: runs }]),
    };
    const result = spawnSync(process.execPath, [script], { env, encoding: "utf8" });
    assert.equal(result.status === 0, passes, result.stderr);
  }
});
