import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

// Each fixture is a fresh git repository, so the checker sees exactly these Markdown files.
function fixture(t: { after(fn: () => void): void }, files: Record<string, string>): string {
  const dir = mkdtempSync(join(tmpdir(), "doc-currency-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  execFileSync("git", ["init", "-q", dir]);
  for (const [file, text] of Object.entries(files)) {
    mkdirSync(join(dir, dirname(file)), { recursive: true });
    writeFileSync(join(dir, file), text);
  }
  return dir;
}

function check(dir: string, args: string[] = []) {
  return spawnSync(process.execPath, [resolve("scripts/check-doc-currency.mjs"), ...args], {
    cwd: dir,
    encoding: "utf8",
  });
}

void test("current docs fail on retired command forms and unrecorded missing paths", (t) => {
  // Lines 1-4 are errors. Line 5 names its history, line 6 is a bare word, line 7 exists.
  const dir = fixture(t, {
    "docs/current.md": [
      "Run `nucleus complete <id>` to close the task.",
      "The `set_lane` control sets the lanes.",
      "Tag leads with `lead.set-tags`.",
      "Dispatch lives in `core/dispatch/prompts.ts`.",
      "`service/old.ts` was removed in the cutover.",
      "The owner verb `complete` closes an accepted report.",
      "See `docs/current.md` for this page.",
      "",
    ].join("\n"),
    // Retired specs are out of scope: they keep every retired form and path.
    "docs/knowledge/specs/retired/054-required-proof-admission.md":
      "`nucleus complete`, `set_lane`, `lead.set-tags` and `core/dispatch/prompts.ts`.\n",
  });
  const result = check(dir);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /docs\/current\.md:1: retired name `nucleus complete`/);
  assert.match(result.stderr, /docs\/current\.md:2: retired name `set_lane`/);
  assert.match(result.stderr, /docs\/current\.md:3: retired name `lead\.set-tags`/);
  assert.match(
    result.stderr,
    /docs\/current\.md:4: missing source path `core\/dispatch\/prompts\.ts`/,
  );
  assert.doesNotMatch(result.stderr, /docs\/current\.md:[567]:/);
  assert.doesNotMatch(result.stderr, /retired\/054/);
  assert.equal(result.stderr.trim().split("\n").length, 4);
});

void test("baseline grandfathers recorded paths and fails once an entry goes stale", (t) => {
  const dir = fixture(t, { "docs/legacy.md": "The engine is `core/old.ts`.\n" });
  assert.equal(check(dir).status, 1);

  // Regenerating records the missing path, after which the check passes.
  assert.equal(check(dir, ["--write-baseline"]).status, 0);
  assert.deepEqual(
    JSON.parse(readFileSync(join(dir, "scripts/doc-currency-baseline.json"), "utf8")),
    {
      "docs/legacy.md": ["core/old.ts"],
    },
  );
  assert.equal(check(dir).status, 0);

  // Fixing the reference leaves a baseline entry that no longer applies, which must be removed.
  writeFileSync(join(dir, "docs/legacy.md"), "The engine is documented elsewhere.\n");
  const stale = check(dir);
  assert.equal(stale.status, 1);
  assert.match(stale.stderr, /stale entry for docs\/legacy\.md: `core\/old\.ts`/);
});
