import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  chmodSync,
  existsSync,
  mkdtempSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { tmpdir } from "node:os";
import { pathToFileURL } from "node:url";
import { test } from "node:test";
import { prepareLocks, recoverLocks } from "./release-sync-lock.mjs";

const cargo = 'version = 4\n\n[[package]]\nname = "nucleus-cli"\nversion = "0.1.0"\n';
const npm = '{"name":"nucleus","version":"0.1.0","packages":{"":{"version":"0.1.0"}}}\n';
function fixture(t) {
  const root = mkdtempSync(
    join(process.env.NUCLEUS_SCRATCH_ROOT || tmpdir(), "release-lock-test-"),
  );
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "engine"));
  writeFileSync(join(root, "engine/Cargo.lock"), cargo);
  writeFileSync(join(root, "package-lock.json"), npm);
  writeFileSync(join(root, ".gitignore"), ".effigy\n");
  const git = (...args) => execFileSync("git", args, { cwd: root, encoding: "utf8" });
  git("init", "-q");
  git("config", "user.name", "Synthetic");
  git("config", "user.email", "synthetic@example.invalid");
  git("add", ".");
  git("commit", "-qm", "fixture");
  return { root, git };
}
const members = [{ name: "nucleus-cli", version: "0.1.0" }];

void test("lock preparation restores both files and index after a failure", (t) => {
  for (const failingStep of ["engine/Cargo.lock", "package-lock.json", "staged"]) {
    const { root, git } = fixture(t);
    assert.throws(
      () =>
        prepareLocks(root, "0.2.0", members, (step) => {
          if (step === failingStep) throw Error("injected failure");
        }),
      /injected failure/,
    );
    assert.equal(readFileSync(join(root, "engine/Cargo.lock"), "utf8"), cargo);
    assert.equal(readFileSync(join(root, "package-lock.json"), "utf8"), npm);
    assert.equal(git("status", "--porcelain"), "");
  }
});

void test("recovery restores an interrupted preparation and refuses unexpected edits", (t) => {
  const { root, git } = fixture(t);
  prepareLocks(root, "0.2.0", members);
  assert.match(readFileSync(join(root, "engine/Cargo.lock"), "utf8"), /version = "0.2.0"/);
  assert.equal(JSON.parse(readFileSync(join(root, "package-lock.json"))).version, "0.2.0");
  writeFileSync(join(root, "package-lock.json"), "other work\n");
  assert.throws(() => recoverLocks(root), /unexpected edits/);
  git("restore", "--worktree", "--", "package-lock.json");
  recoverLocks(root);
  assert.equal(git("status", "--porcelain"), "");
  assert.equal(readFileSync(join(root, "engine/Cargo.lock"), "utf8"), cargo);
  assert.equal(readFileSync(join(root, "package-lock.json"), "utf8"), npm);
});

void test("a failed release restores the locks and requires abort before resume", (t) => {
  const { root, git } = fixture(t);
  // Keep test commands out of the synthetic checkout's tracked tree.
  const tool = mkdtempSync(join(process.env.NUCLEUS_SCRATCH_ROOT || tmpdir(), "release-tool-"));
  t.after(() => rmSync(tool, { recursive: true, force: true }));
  const helper = join(tool, "prepare.mjs");
  const moduleUrl = pathToFileURL(resolve("scripts/release-sync-lock.mjs")).href;
  writeFileSync(
    helper,
    `import { prepareLocks } from ${JSON.stringify(moduleUrl)}; prepareLocks(process.cwd(), '0.2.0', [{name:'nucleus-cli',version:'0.1.0'}]); process.exit(1);`,
  );
  const effigy = join(tool, "effigy");
  writeFileSync(
    effigy,
    `#!/bin/sh\nif [ "$2" = abort ]; then exit 0; fi\nexec '${process.execPath}' '${helper}'\n`,
  );
  chmodSync(effigy, 0o755);
  const env = { ...process.env, PATH: `${tool}:${process.env.PATH}` };
  const wrapper = resolve("scripts/release-run.mjs");
  let result = spawnSync(process.execPath, [wrapper, "run"], { cwd: root, env, encoding: "utf8" });
  assert.equal(result.status, 1, result.stderr);
  assert.equal(git("status", "--porcelain"), "");
  assert.ok(existsSync(join(root, ".effigy", "nucleus-release-recovered")));
  result = spawnSync(process.execPath, [wrapper, "resume", "example"], {
    cwd: root,
    env,
    encoding: "utf8",
  });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /abort --yes/);
  result = spawnSync(process.execPath, [wrapper, "abort", "--yes"], {
    cwd: root,
    env,
    encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(existsSync(join(root, ".effigy", "nucleus-release-recovered")), false);
});
