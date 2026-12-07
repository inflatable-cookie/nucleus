import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import { fileURLToPath } from "node:url";

const installer = fileURLToPath(
  new URL("../scripts/install-engine-release.mjs", import.meta.url),
);
const revision = "1234567890abcdef1234567890abcdef12345678";
const native = process.platform === "darwin" && process.arch === "arm64";

const makeArchive = String.raw`
import gzip, hashlib, io, json, sys, tarfile
from pathlib import Path

archive, case, revision = sys.argv[1:]
archive = Path(archive)
metadata = {"version": "1.2.3", "sourceCommit": revision, "platform": "aarch64-apple-darwin"}
if case == "wrong-platform":
    metadata["platform"] = "x86_64-apple-darwin"
binary = b"synthetic executable"
digest = hashlib.sha256(binary).hexdigest()
if case == "bad-inner":
    digest = "0" * 64
if case == "malformed-inner":
    digest += "  nucleus\n" + digest
with tarfile.open(archive, "w:gz") as tar:
    for name in ("board-assets", "skills", "skills/nucleus"):
        member = tarfile.TarInfo(name)
        member.type = tarfile.DIRTYPE
        tar.addfile(member)
    files = {
        "nucleus": binary,
        "nucleus.sha256": (digest + "  nucleus\n").encode(),
        "board-assets/index.html": b"<html></html>",
        "board-assets/app.js": b"// board",
        "skills/nucleus/SKILL.md": b"# Test skill",
        "skills/nucleus/batch.md": b"# Batch tasks",
        "skills/nucleus/operator-admin.md": b"# Operator administration",
        "release.json": json.dumps(metadata).encode(),
    }
    if case == "traversal":
        files["../outside"] = b"escaped"
    if case == "missing-file":
        del files["board-assets/app.js"]
    for name, content in files.items():
        member = tarfile.TarInfo(name)
        if name == "nucleus" and case in ("symlink", "hardlink"):
            member.type = tarfile.SYMTYPE if case == "symlink" else tarfile.LNKTYPE
            member.linkname = "../../outside"
            tar.addfile(member)
        else:
            member.size = len(content)
            tar.addfile(member, io.BytesIO(content))
if case == "truncated-gzip":
    archive.write_bytes(archive.read_bytes()[:-8])
if case == "missing-end-blocks":
    payload = gzip.decompress(archive.read_bytes()).rstrip(b"\0")
    archive.write_bytes(gzip.compress(payload + bytes(-len(payload) % 512)))
digest = hashlib.sha256(archive.read_bytes()).hexdigest()
if case == "bad-outer":
    digest = "0" * 64
if case == "malformed-outer":
    digest = digest[:-1]
archive.with_suffix(".gz.sha256").write_text(f"{digest}  {archive.name}\n")
`;

function fixture(t: TestContext, fixtureCase: string) {
  const root = mkdtempSync(join(tmpdir(), "engine-release-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const archive = join(root, "nucleus-v1.2.3-aarch64-apple-darwin.tar.gz");
  const builds = join(root, "builds");
  mkdirSync(builds);
  execFileSync("python3", ["-c", makeArchive, archive, fixtureCase, revision]);
  return {
    root,
    releases: join(builds, "releases"),
    install: () =>
      spawnSync(process.execPath, [installer, archive, builds], {
        encoding: "utf8",
      }),
  };
}

const refusals = [
  ["traversal", /unexpected or duplicate archive path/i],
  ["symlink", /unexpected archive member type/i],
  ["hardlink", /unexpected archive member type/i],
  ["bad-outer", /SHA-256 mismatch for nucleus-v1/],
  ["malformed-outer", /malformed SHA-256 sidecar for nucleus-v1/i],
  ["bad-inner", /SHA-256 mismatch for nucleus\./],
  ["malformed-inner", /malformed SHA-256 sidecar for nucleus\./i],
  ["wrong-platform", /expected an engine release for aarch64-apple-darwin/i],
  ["missing-file", /incomplete engine release archive/i],
  ["missing-end-blocks", /missing end blocks/i],
  ["truncated-gzip", /compressed file ended/i],
] satisfies [string, RegExp][];

for (const [fixtureCase, diagnostic] of refusals) {
  test(`the installer refuses ${fixtureCase} and leaves no release`, (t) => {
    const { root, releases, install } = fixture(t, fixtureCase);
    const result = install();
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, diagnostic);
    assert.deepEqual(readdirSync(releases), []);
    assert.equal(existsSync(join(root, "outside")), false);
  });
}

test(
  "the installer publishes a complete release once",
  { skip: !native },
  (t) => {
    const { releases, install } = fixture(t, "complete");
    const result = install();
    const release = join(releases, revision);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout.trim(), release);
    assert.deepEqual(readdirSync(releases), [revision]);
    assert.deepEqual(readdirSync(release).sort(), [
      "board-assets",
      "nucleus",
      "nucleus.sha256",
      "release.json",
      "skills",
    ]);
    assert.equal(
      readFileSync(join(release, "board-assets", "app.js"), "utf8"),
      "// board",
    );
    assert.equal(
      readFileSync(join(release, "skills", "nucleus", "SKILL.md"), "utf8"),
      "# Test skill",
    );
    const binary = join(release, "nucleus");
    assert.equal(statSync(binary).mode & 0o777, 0o700);
    const second = install();
    assert.equal(second.status, 1, second.stderr);
    assert.match(second.stderr, /engine release already exists/i);
    assert.deepEqual(readdirSync(releases), [revision]);
    assert.equal(readFileSync(binary, "utf8"), "synthetic executable");
  },
);
