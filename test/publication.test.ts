import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { checkPublication, publicationDenylist } from "../scripts/check-publication.mjs";

const script = fileURLToPath(new URL("../scripts/check-publication.mjs", import.meta.url));
const env = { ...process.env, NUCLEUS_PUBLICATION_DENYLIST: "" };
function fixture(files: Record<string, string | Buffer>) {
  const root = mkdtempSync(join(tmpdir(), "publication-"));
  execFileSync("git", ["init", "--quiet"], { cwd: root });
  for (const [file, content] of Object.entries(files)) write(root, file, content);
  execFileSync("git", ["add", "--all"], { cwd: root });
  return root;
}
function write(root: string, file: string, content: string | Buffer) {
  mkdirSync(dirname(join(root, file)), { recursive: true });
  writeFileSync(join(root, file), content);
}
function cli(root: string) {
  return spawnSync(process.execPath, [script], { cwd: root, env, encoding: "utf8" });
}
// A denylist outside the fixture repository, so its names are never indexed.
const namesDir = mkdtempSync(join(tmpdir(), "publication-names-"));
writeFileSync(join(namesDir, "names.txt"), "synthetic-consumer\n");
const namedEnv = { ...env, NUCLEUS_PUBLICATION_DENYLIST: join(namesDir, "names.txt") };
function namedCli(root: string) {
  return spawnSync(process.execPath, [script], { cwd: root, env: namedEnv, encoding: "utf8" });
}

void test("publication CLI refuses a clean tree when no private names are loaded", () => {
  const root = fixture({
    "README.md": "Project examples use example/repo, ~/work and /workspace/root/source.\n",
    "app/index.html": "<title>Board</title>",
  });
  write(root, "untracked.log", "Untracked evidence remains local.");
  const result = cli(root);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /Publication check failed \(0 private name\(s\) loaded\)/);
  assert.match(result.stderr, /no private names are loaded/);
});

void test("publication CLI accepts a clean tracked tree once a denylist loads names", () => {
  const root = fixture({
    "README.md": "Project examples use example/repo, ~/work and /workspace/root/source.\n",
    "app/index.html": "<title>Board</title>",
  });
  write(root, "untracked.log", "Untracked evidence remains local.");
  const result = namedCli(root);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /Publication check passed \(1 private name\(s\) loaded/);
});

void test("publication CLI rejects planted private names without printing the private match", () => {
  const secret = "private" + "-consumer-sample";
  const root = fixture({ "README.md": `Example: ${secret.toUpperCase()}.` });
  write(root, ".publication-denylist", `# Local names only\n${secret}\n`);
  const result = cli(root);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /README.md: private name/);
  assert.ok(!result.stderr.toLowerCase().includes(secret));
  console.log("Planted private-name sample: rejected.");
});

void test("publication CLI rejects planted absolute home and volume paths including Windows homes", () => {
  for (const sample of [
    join("/", "Users", "example", "work"),
    join("/", "home", "example", "work"),
    join("/", "root", "work"),
    join("/", "var", "root", "work"),
    "file://" + join("/", "Users", "example", "work"),
    "file://localhost" + join("/", "Users", "example", "work"),
    join("/", "Volumes", "example-volume", "work"),
    ["C:", "Users", "example", "work"].join("\\"),
    ["C:", "Users", "example", "work"].join(String.raw`\\`),
  ]) {
    const root = fixture({ "example.md": sample });
    const result = cli(root);
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /example.md: absolute home or volume path/);
  }
  console.log("Planted home/volume path samples: rejected.");
});

const unicodeJsonString = (value: string) =>
  '"' +
  [...value]
    .map((char) => String.raw`\u` + char.charCodeAt(0).toString(16).padStart(4, "0"))
    .join("") +
  '"';

void test("publication CLI rejects JSON-escaped machine paths in keys and nested values", () => {
  for (const sample of [
    join("/", "Users", "example", "work"),
    join("/", "Volumes", "example-volume", "work"),
    ["C:", "Users", "example", "work"].join("\\"),
  ]) {
    for (const source of [
      JSON.stringify({ path: sample }).replaceAll("/", String.raw`\/`),
      `{"nested":[{"path":${unicodeJsonString(sample)}}]}`,
      `{${unicodeJsonString(sample)}:"synthetic"}`,
    ]) {
      const root = fixture({ "sample.json": source });
      const result = cli(root);
      assert.equal(result.status, 1, result.stderr);
      assert.match(result.stderr, /sample.json: absolute home or volume path/);
      assert.ok(!result.stderr.includes(sample));
    }
  }
  console.log("Planted JSON-escaped home/volume/Windows path samples: rejected.");
});

void test("publication checks decoded JSON private names without printing the match", () => {
  const secret = "private-consumer-sample";
  for (const source of [
    `{"nested":[${unicodeJsonString(secret)}]}`,
    `{${unicodeJsonString(secret)}:"synthetic"}`,
  ]) {
    const root = fixture({ "sample.json": source });
    write(root, ".publication-denylist", secret);
    const result = cli(root);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /sample.json: private name/);
    assert.ok(!result.stderr.includes(secret));
  }
});

void test("publication preserves escaped regex syntax in JSON data and source files", () => {
  const pattern = String.raw`/^\/Volumes\/([^/]+)(?:\/|$)/`;
  const root = fixture({
    "patterns.json": JSON.stringify({ pattern, nested: ["example/repo", "~/work"] }),
    "matcher.mjs": `const pattern = ${pattern};\n`,
  });
  const result = namedCli(root);
  assert.equal(result.status, 0, result.stderr);
});

void test("publication CLI rejects planted evidence artifacts and binary data", () => {
  for (const [file, content] of [
    ["evidence/screenshot.png", Buffer.from([137, 80, 78, 71, 0])],
    ["notes/session.log", "Execution receipt"],
    ["logs/session.txt", "Execution receipt"],
    ["evidence/colour-moved.html", "<html>comparison</html>"],
    ["evidence/report.html", '<div class="diff">comparison</div>'],
    ["evidence/capture.bin", Buffer.from([0, 1, 2])],
  ] as const) {
    const root = fixture({ [file]: content });
    const result = cli(root);
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, /evidence artifact/);
  }
  console.log("Planted image, log, HTML diff and binary samples: rejected.");
});

void test("publication redacts private filenames from CLI diagnostics", () => {
  const name = "private-consumer";
  const root = fixture({ [`${name}.md`]: "Clean" });
  write(root, ".publication-denylist", name);
  const result = cli(root);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /\[private\]\.md: private name/);
  assert.ok(!result.stderr.includes(name));
});

void test("publication scans indexed content even when the working tree differs", () => {
  const root = fixture({ "README.md": "Clean" });
  write(root, "README.md", join("/", "Users", "example", "work"));
  assert.deepEqual(checkPublication(root, { env }), []);
  execFileSync("git", ["add", "README.md"], { cwd: root });
  write(root, "README.md", "Clean");
  assert.match(checkPublication(root, { env }).join("\n"), /absolute home or volume path/);
  execFileSync("git", ["add", "README.md"], { cwd: root });
  write(root, "private-consumer.md", "Clean content");
  execFileSync("git", ["add", "private-consumer.md"], { cwd: root });
  write(root, ".publication-denylist", "private-consumer");
  assert.match(checkPublication(root, { env }).join("\n"), /private name/);
});

void test("publication allows designated assets and exact synthetic artifacts without hiding sensitive text", () => {
  const image = Buffer.from([137, 80, 78, 71, 0]);
  const root = fixture({
    "docs/assets/diagram.png": image,
    "assets/logo.png": image,
    "engine/assets/icon.svg": '<svg xmlns="http://www.w3.org/2000/svg"/>',
    "test/fixtures/publication/synthetic.png": image,
    "test/fixtures/publication/synthetic.log": "Synthetic output",
    "test/fixtures/publication/synthetic-diff.html": '<div class="diff">Synthetic change</div>',
  });
  assert.deepEqual(checkPublication(root, { env }), []);
  write(root, "test/fixtures/publication/synthetic.log", join("/", "Users", "example", "work"));
  execFileSync("git", ["add", "test/fixtures/publication/synthetic.log"], { cwd: root });
  assert.match(checkPublication(root, { env }).join("\n"), /absolute home or volume path/);
  write(root, "test/fixtures/publication/synthetic.log", "private-consumer");
  execFileSync("git", ["add", "test/fixtures/publication/synthetic.log"], { cwd: root });
  write(root, ".publication-denylist", "private-consumer");
  assert.match(checkPublication(root, { env }).join("\n"), /private name/);
  write(root, "test/fixtures/publication/unlisted.log", "Synthetic");
  execFileSync("git", ["add", "--all"], { cwd: root });
  assert.match(checkPublication(root, { env }).join("\n"), /unlisted.log: evidence artifact/);
});

void test("publication loads local configuration, honors environment precedence and fails for missing configured input", () => {
  const root = fixture({ "README.md": "Clean" });
  write(root, ".agents.local.env", 'NUCLEUS_PUBLICATION_DENYLIST="local-names.txt"\n');
  write(root, "local-names.txt", "# comment\n\nprivate-consumer\n");
  assert.deepEqual(publicationDenylist(root, {}), ["private-consumer"]);
  write(root, "other-names.txt", "other-consumer");
  assert.deepEqual(publicationDenylist(root, { NUCLEUS_PUBLICATION_DENYLIST: "other-names.txt" }), [
    "other-consumer",
  ]);
  assert.throws(
    () => publicationDenylist(root, { NUCLEUS_PUBLICATION_DENYLIST: "missing.txt" }),
    /Configured publication denylist is missing/,
  );
  write(root, "malformed.txt", Buffer.from([0]));
  assert.throws(
    () => publicationDenylist(root, { NUCLEUS_PUBLICATION_DENYLIST: "malformed.txt" }),
    /must be UTF-8 text/,
  );
});

void test("publication synthetic volume exceptions apply only to the exact file and prefix", () => {
  const sample = join("/", "Volumes", "example-volume", "queue");
  const root = fixture({ "test/backups-panel-ui.test.ts": sample });
  assert.deepEqual(checkPublication(root, { env }), []);
  write(
    root,
    "test/backups-panel-ui.test.ts",
    sample.replace("example-volume", "example-volume-other"),
  );
  execFileSync("git", ["add", "test/backups-panel-ui.test.ts"], { cwd: root });
  assert.match(checkPublication(root, { env }).join("\n"), /absolute home or volume path/);
  write(root, "test/backups-panel-ui.test.ts", `${sample}/../../other-volume/file`);
  execFileSync("git", ["add", "test/backups-panel-ui.test.ts"], { cwd: root });
  assert.match(checkPublication(root, { env }).join("\n"), /absolute home or volume path/);
  write(root, "test/backups-panel-ui.test.ts", sample);
  write(root, "test/unlisted.test.ts", sample);
  execFileSync("git", ["add", "--all"], { cwd: root });
  assert.match(
    checkPublication(root, { env }).join("\n"),
    /unlisted.test.ts: absolute home or volume path/,
  );
  write(root, "test/backups-panel-ui.test.ts", `${sample} private-consumer`);
  write(root, ".publication-denylist", "private-consumer");
  execFileSync("git", ["add", "test/backups-panel-ui.test.ts"], { cwd: root });
  assert.match(
    checkPublication(root, { env }).join("\n"),
    /backups-panel-ui.test.ts: private name/,
  );
});

void test("publication scans symlink targets without reading through them", () => {
  const root = fixture({ "README.md": "Clean" });
  symlinkSync(join("/", "Users", "example", "nonexistent"), join(root, "machine-link"));
  symlinkSync("README.md", join(root, "portable-link"));
  execFileSync("git", ["add", "--all"], { cwd: root });
  assert.deepEqual(checkPublication(root, { env }), ["machine-link: absolute home or volume path"]);
});

void test("publication checks indexed files even if missing from the working tree", () => {
  const root = fixture({ "README.md": "Clean" });
  unlinkSync(join(root, "README.md"));
  assert.deepEqual(checkPublication(root, { env }), []);
  execFileSync("git", ["add", "--update"], { cwd: root });
  assert.deepEqual(checkPublication(root, { env }), []);
});

void test("publication linked worktrees inherit the primary checkout denylist unless overridden", () => {
  const primary = fixture({
    "README.md": "Clean",
    ".gitignore": ".publication-denylist\n.agents.local.env\n",
  });
  execFileSync(
    "git",
    ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "init"],
    { cwd: primary },
  );
  write(primary, ".publication-denylist", "private-consumer\n");
  const worktree = join(mkdtempSync(join(tmpdir(), "publication-wt-")), "checkout");
  execFileSync("git", ["worktree", "add", "--detach", worktree, "HEAD"], { cwd: primary });
  try {
    assert.deepEqual(publicationDenylist(worktree, {}), ["private-consumer"]);
    const clean = cli(worktree);
    assert.equal(clean.status, 0, clean.stderr);
    assert.match(clean.stdout, /Publication check passed \(1 private name\(s\) loaded/);

    write(worktree, "README.md", "Mentions private-consumer here.");
    execFileSync("git", ["add", "README.md"], { cwd: worktree });
    const rejected = cli(worktree);
    assert.equal(rejected.status, 1);
    assert.match(rejected.stderr, /README\.md: private name/);

    write(worktree, ".publication-denylist", "worktree-only-name\n");
    assert.deepEqual(publicationDenylist(worktree, {}), ["worktree-only-name"]);
    assert.deepEqual(checkPublication(worktree, { env }), []);
  } finally {
    execFileSync("git", ["worktree", "remove", "--force", worktree], { cwd: primary });
  }
});

void test("publication linked worktrees inherit primary .agents.local.env denylist when unset in env", () => {
  const primary = fixture({ "README.md": "Clean", ".gitignore": ".agents.local.env\n" });
  execFileSync(
    "git",
    ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "init"],
    { cwd: primary },
  );
  write(primary, "custom-names.txt", "private-consumer\n");
  write(primary, ".agents.local.env", 'NUCLEUS_PUBLICATION_DENYLIST="custom-names.txt"\n');
  const worktree = join(mkdtempSync(join(tmpdir(), "publication-wt-")), "checkout");
  execFileSync("git", ["worktree", "add", "--detach", worktree, "HEAD"], { cwd: primary });
  try {
    assert.deepEqual(publicationDenylist(worktree, {}), ["private-consumer"]);
  } finally {
    execFileSync("git", ["worktree", "remove", "--force", worktree], { cwd: primary });
  }
});

void test("publication documented false positives mask only the exact phrase in the named file", () => {
  const word = ["mon", "key"].join("");
  const phrase = ["mon", "key-patched"].join("");
  const csv = "docs/knowledge/quality/code/retired/N5.csv";
  const root = fixture({ [csv]: `createAgent is ${phrase} in the constructor\n` });
  write(root, ".publication-denylist", `${word}\n`);
  assert.deepEqual(checkPublication(root, { env }), []);

  write(root, csv, `createAgent is ${phrase} beside bare ${word}\n`);
  execFileSync("git", ["add", csv], { cwd: root });
  assert.deepEqual(checkPublication(root, { env }), [`${csv}: private name`]);

  write(root, csv, `createAgent is ${phrase} in the constructor\n`);
  write(root, "docs/other.md", `Unlisted ${phrase} text\n`);
  execFileSync("git", ["add", csv, "docs/other.md"], { cwd: root });
  assert.deepEqual(checkPublication(root, { env }), ["docs/other.md: private name"]);
});
