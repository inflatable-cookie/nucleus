import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";

const script = resolve("scripts/release-github.mjs");
const digest = (data) => createHash("sha256").update(data).digest("hex");
const tag = "v0.2.0";
const commit = "a".repeat(40);
const names = [
  `nucleus-${tag}-aarch64-apple-darwin.tar.gz`,
  `nucleus-${tag}-aarch64-apple-darwin.tar.gz.sha256`,
];
function fixture(t, state) {
  const root = mkdtempSync(
    join(process.env.NUCLEUS_SCRATCH_ROOT || tmpdir(), "release-github-test-"),
  );
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const bin = join(root, "bin");
  const assets = join(root, "assets");
  const candidate = join(root, "candidate");
  mkdirSync(bin);
  mkdirSync(assets);
  mkdirSync(candidate);
  const files = names.map((name, index) => {
    const path = join(candidate, name);
    const data = `synthetic-${index}`;
    writeFileSync(path, data);
    writeFileSync(join(assets, name), data);
    return { path, sha256: digest(data) };
  });
  const input = join(root, "input.json");
  const output = join(root, "output.json");
  writeFileSync(
    input,
    JSON.stringify({
      schema: "effigy.release.input.v1",
      candidate_commit: commit,
      identities: [{ tag }],
      artifacts: [{ name: "engine", files }],
    }),
  );
  const git = `#!/bin/sh\nprintf '%s\\trefs/tags/${tag}^{}\\n' '${commit}'\n`;
  const release = JSON.stringify({
    draft: false,
    html_url: "https://example.test/release",
    assets: names.map((name) => ({ name, state: "uploaded" })),
  });
  const gh = `#!/bin/sh\ncase "$1" in\nrepo) echo 'example/repo';;\napi) if [ "$STATE" = absent ]; then printf 'HTTP/2.0 404 Not Found\\r\\n\\r\\n'; exit 1; fi; printf 'HTTP/2.0 200 OK\\r\\n\\r\\n%s' "$RELEASE";;\nrelease) shift; if [ "$1" = download ]; then while [ "$1" != --dir ]; do shift; done; cp "$ASSETS"/* "$2"/; else exit 91; fi;;\nesac\n`;
  for (const [name, content] of [
    ["git", git],
    ["gh", gh],
  ]) {
    const path = join(bin, name);
    writeFileSync(path, content);
    chmodSync(path, 0o755);
  }
  const env = {
    ...process.env,
    PATH: `${bin}:${process.env.PATH}`,
    NUCLEUS_SCRATCH_ROOT: root,
    EFFIGY_RELEASE_INPUT: input,
    EFFIGY_RELEASE_OUTPUT: output,
    STATE: state,
    RELEASE: release,
    ASSETS: assets,
  };
  return { root, assets, output, env };
}

void test("release check distinguishes absent, complete and conflicting assets", (t) => {
  for (const [state, expected] of [
    ["absent", false],
    ["complete", true],
    ["conflicting", "unknown"],
  ]) {
    const { assets, output, env } = fixture(t, state);
    if (state === "conflicting") writeFileSync(join(assets, names[0]), "different");
    const result = spawnSync(process.execPath, [script, "check"], { env, encoding: "utf8" });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(JSON.parse(readFileSync(output)).committed, expected);
  }
});
