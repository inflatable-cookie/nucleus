import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const script = fileURLToPath(new URL("../scripts/test-baseline.mjs", import.meta.url));

void test("baseline reuses dependencies only for matching lockfiles", () => {
  for (const differs of [false, true]) {
    const root = mkdtempSync(join(tmpdir(), "baseline-test-"));
    const repo = join(root, "repo");
    const bin = join(root, "bin");
    mkdirSync(repo);
    mkdirSync(bin);
    const git = (...args: string[]) => execFileSync("git", args, { cwd: repo });
    git("init", "--quiet");
    git("config", "user.name", "Test");
    git("config", "user.email", "test@example.com");
    writeFileSync(join(repo, "package-lock.json"), "baseline");
    git("add", "package-lock.json");
    git("commit", "--quiet", "-m", "baseline");
    git("update-ref", "refs/remotes/origin/main", "HEAD");
    if (differs) writeFileSync(join(repo, "package-lock.json"), "candidate");
    mkdirSync(join(repo, "node_modules"));
    const log = join(root, "commands");
    writeFileSync(
      join(bin, "npm"),
      '#!/bin/sh\nprintf "npm %s\\n" "$*" >> "$BASELINE_TEST_LOG"\nmkdir node_modules\n',
      { mode: 0o755 },
    );
    writeFileSync(
      join(bin, "effigy"),
      '#!/bin/sh\nif [ -L node_modules ]; then echo linked >> "$BASELINE_TEST_LOG"; else echo installed >> "$BASELINE_TEST_LOG"; fi\n',
      { mode: 0o755 },
    );
    const result = spawnSync(process.execPath, [script, "test/example.test.ts"], {
      cwd: repo,
      env: {
        ...process.env,
        TMPDIR: root,
        PATH: `${bin}:${process.env.PATH}`,
        BASELINE_TEST_LOG: log,
      },
      encoding: "utf8",
    });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(readFileSync(log, "utf8"), differs ? "npm ci\ninstalled\n" : "linked\n");
    assert.equal(
      git("worktree", "list", "--porcelain")
        .toString()
        .match(/^worktree /gm)?.length,
      1,
    );
  }
});
