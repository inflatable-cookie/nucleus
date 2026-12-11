import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  committedRunProblem,
  GRAPH_ROOTS,
  isGraphNode,
  isTestFile,
  resolveLocal,
  selectAffected,
} from "../scripts/test-affected.mjs";

/** A fixture tree: each path maps to its text; every path exists at the ref. */
function tree(files: Record<string, string>) {
  return {
    files: new Set(Object.keys(files)),
    sources: new Map(Object.entries(files).filter(([path]) => isGraphNode(path))),
  };
}

function selected(result: ReturnType<typeof selectAffected>) {
  return result.tests.map((entry) => entry.file);
}

const base = {
  "shared/x.ts": "export const x = 1;",
  "shared/y.ts": "import { x } from './x';\nexport const y = x;",
  "shared/unrelated.ts": "export const unrelated = 2;",
  "test/a.test.ts": "import { x } from '../shared/x';\n",
  "test/b.test.ts": "import { y } from '../shared/y';\n",
  "test/unrelated.test.ts": "import { unrelated } from '../shared/unrelated';\n",
};

void test("every graph root exists as a repository directory", () => {
  const repositoryRoot = dirname(import.meta.dirname);
  for (const root of GRAPH_ROOTS) {
    const path = join(repositoryRoot, root);
    assert.ok(
      existsSync(path) && statSync(path).isDirectory(),
      `${root} is not a repository directory`,
    );
  }
});

void test("a direct importer of a changed file is selected, and an unrelated test is not", () => {
  const { files, sources } = tree(base);
  const result = selectAffected({ changed: ["shared/x.ts"], files, sources });
  assert.ok(selected(result).includes("test/a.test.ts"));
  assert.ok(!selected(result).includes("test/unrelated.test.ts"));
  // The import specifier also names the path, so the chain comes first and the literal second.
  assert.equal(
    result.tests.find((entry) => entry.file === "test/a.test.ts")?.reasons[0],
    "test/a.test.ts → shared/x.ts",
  );
});

void test("a test reaching the change only through a production module is not selected: that sweep is milestone QA", () => {
  const { files, sources } = tree(base);
  const result = selectAffected({ changed: ["shared/x.ts"], files, sources });
  assert.ok(
    !selected(result).includes("test/b.test.ts"),
    "test/b imports y, which imports x: a hub-style chain",
  );
  assert.deepEqual(result.deferred, []);
});

void test("a hub module selects only its direct importers, not every test that reaches it", () => {
  const hub: Record<string, string> = { "shared/hub.ts": "export const hub = 1;" };
  for (let i = 0; i < 30; i++) {
    hub[`shared/m${i}.ts`] = "import { hub } from './hub';\nexport const m = hub;";
    hub[`test/m${i}.test.ts`] = `import { m } from '../shared/m${i}';\n`;
  }
  hub["test/hub.test.ts"] = "import { hub } from '../shared/hub';\n";
  const { files, sources } = tree(hub);
  assert.deepEqual(selected(selectAffected({ changed: ["shared/hub.ts"], files, sources })), [
    "test/hub.test.ts",
  ]);
});

void test("past the cap the nearest files run and the rest are deferred to milestone QA", () => {
  const many: Record<string, string> = {
    "shared/x.ts": "export const x = 1;",
    "test/changed.test.ts": "export {};",
  };
  for (let i = 0; i < 5; i++) many[`test/i${i}.test.ts`] = "import { x } from '../shared/x';\n";
  for (let i = 0; i < 5; i++) many[`test/n${i}.test.ts`] = "const fixture = 'shared/x.ts';\n";
  const { files, sources } = tree(many);
  const result = selectAffected({
    changed: ["shared/x.ts", "test/changed.test.ts"],
    files,
    sources,
    max: 4,
  });
  assert.equal(result.tests.length, 4);
  assert.ok(selected(result).includes("test/changed.test.ts"), "a changed test always comes first");
  assert.ok(
    selected(result).every((file) => !file.startsWith("test/n")),
    "importers outrank path literals",
  );
  assert.equal(result.deferred.length, 7);
});

void test("a test that names a changed file by path is selected without importing it", () => {
  const { files, sources } = tree({
    "test/reads.test.ts":
      "const data = readFileSync(join(root, 'test/fixtures/data.json'), 'utf8');\n",
    "test/fixtures/data.json": "{}",
    "test/other.test.ts": "const data = readFileSync('elsewhere.json', 'utf8');\n",
  });
  const result = selectAffected({ changed: ["test/fixtures/data.json"], files, sources });
  assert.deepEqual(selected(result), ["test/reads.test.ts"]);
  assert.deepEqual(result.tests[0]?.reasons, ["names test/fixtures/data.json"]);
});

void test("a path named relative to a test directory selects the test", () => {
  const { files, sources } = tree({
    "test/relative.test.ts": "const data = new URL('./fixtures/data.json', import.meta.url);\n",
    "test/fixtures/data.json": "{}",
  });
  assert.deepEqual(
    selected(selectAffected({ changed: ["test/fixtures/data.json"], files, sources })),
    ["test/relative.test.ts"],
  );
});

void test("each Rust wire fixture selects the wire parser test that loads it by literal path", () => {
  // The real wire test, not a copy: if it ever builds fixture paths by template
  // again, no fixture change selects it and this fails.
  const wireTest = readFileSync(new URL("./rust-wire-fixtures.test.ts", import.meta.url), "utf8");
  const fixtures = ["list", "detail", "history", "planning", "settings", "next"].map(
    (name) => `test/fixtures/rust-${name}.json`,
  );
  const files = {
    "test/rust-wire-fixtures.test.ts": wireTest,
    ...Object.fromEntries(fixtures.map((path) => [path, "{}"])),
  };
  const { files: known, sources } = tree(files);
  for (const path of fixtures) {
    const result = selectAffected({ changed: [path], files: known, sources });
    assert.ok(
      selected(result).includes("test/rust-wire-fixtures.test.ts"),
      `${path} selects the wire parser test`,
    );
    assert.deepEqual(
      result.tests.find((entry) => entry.file === "test/rust-wire-fixtures.test.ts")?.reasons,
      [`names ${path}`],
      `${path} is selected by its literal path`,
    );
  }
});

void test("a test that walks a directory is selected by the directory literal", () => {
  const { files, sources } = tree({
    "test/walk.test.ts": "const dirs = [join(root, 'client')];\n",
    "client/screen.tsx": "export const screen = 1;",
    "test/unrelated.test.ts": "const dirs = [join(root, 'shared')];\n",
  });
  const result = selectAffected({ changed: ["client/screen.tsx"], files, sources });
  assert.deepEqual(selected(result), ["test/walk.test.ts"]);
  assert.deepEqual(result.tests[0]?.reasons, ["reads directory client"]);
});

void test("a changed test file is always selected, even without an importer", () => {
  const { files, sources } = tree({
    "test/lonely.test.ts": "import assert from 'node:assert/strict';\n",
  });
  const result = selectAffected({ changed: ["test/lonely.test.ts"], files, sources });
  assert.deepEqual(selected(result), ["test/lonely.test.ts"]);
  assert.deepEqual(result.tests[0]?.reasons, ["changed test"]);
});

void test("a changed test support module selects its importers and not other tests", () => {
  const { files, sources } = tree({
    "test/support/helper.ts": "export const helper = 1;",
    "test/uses-helper.test.ts": "import { helper } from './support/helper';\n",
    "test/no-helper.test.ts": "import { x } from '../shared/x';\n",
    "shared/x.ts": "export const x = 1;",
  });
  assert.deepEqual(
    selected(selectAffected({ changed: ["test/support/helper.ts"], files, sources })),
    ["test/uses-helper.test.ts"],
  );
});

void test("retired entries stay out of the affected set even when they share a changed fixture", () => {
  const active = "test/board.test.ts";
  const retired = "test/legacy.test.ts";
  const fixture = "test/support/fixture.ts";
  const { files, sources } = tree({
    [active]: "import './support/fixture';",
    [retired]: "import './support/fixture';",
    [fixture]: "export {};",
  });
  const result = selectAffected({
    changed: [fixture, retired],
    files,
    sources,
    testFiles: [active],
  });
  assert.deepEqual(selected(result), [active]);
});

void test("a shard case file is reached through its entry", () => {
  const { files, sources } = tree({
    "test/shard-1.test.ts": "require('./shard.cases');\n",
    "test/shard.cases.ts": "import { x } from '../shared/x';\n",
    "shared/x.ts": "export const x = 1;",
  });
  assert.deepEqual(selected(selectAffected({ changed: ["shared/x.ts"], files, sources })), [
    "test/shard-1.test.ts",
  ]);
});

void test("a declaration edit selects the importers of its implementation", () => {
  const { files, sources } = tree({
    "scripts/tool.mjs": "export const tool = 1;",
    "scripts/tool.d.mts": "export const tool: number;",
    "test/tool.test.ts": "import { tool } from '../scripts/tool.mjs';\n",
  });
  assert.deepEqual(selected(selectAffected({ changed: ["scripts/tool.d.mts"], files, sources })), [
    "test/tool.test.ts",
  ]);
});

void test("a deleted changed file still selects the tests that imported it", () => {
  const { files, sources } = tree({
    "test/gone.test.ts": "import { gone } from '../shared/gone';\n",
  });
  assert.deepEqual(selected(selectAffected({ changed: ["shared/gone.ts"], files, sources })), [
    "test/gone.test.ts",
  ]);
});

void test("a changed file outside the graph and the docs is reported as unmapped, never a full suite", () => {
  const { files, sources } = tree(base);
  const result = selectAffected({
    changed: ["package.json", "docs/knowledge/vision.md"],
    files,
    sources,
  });
  assert.deepEqual(result.tests, []);
  assert.deepEqual(result.unmapped, ["package.json"]);
});

void test("a documentation-only change selects no test unless a test names it", () => {
  const { files, sources } = tree(base);
  assert.deepEqual(
    selectAffected({ changed: ["docs/knowledge/vision.md"], files, sources }).tests,
    [],
  );
});

void test("specifiers resolve through emitted extensions and index files", () => {
  const known = new Set(["shared/a.ts", "shared/b/index.tsx", "scripts/c.mts", "test/d.cases.ts"]);
  assert.equal(resolveLocal(known, "test/t.ts", "../shared/a.js"), "shared/a.ts");
  assert.equal(resolveLocal(known, "test/t.ts", "../shared/b"), "shared/b/index.tsx");
  assert.equal(resolveLocal(known, "test/t.ts", "../scripts/c.mjs"), "scripts/c.mts");
  assert.equal(resolveLocal(known, "test/t.ts", "./d.cases"), "test/d.cases.ts");
  assert.equal(resolveLocal(known, "test/t.ts", "node:test"), null);
});

void test("the graph covers the source trees and the test tree only", () => {
  assert.equal(isGraphNode("shared/example.ts"), true);
  assert.equal(isGraphNode("docs/knowledge/vision.md"), false);
  assert.equal(isGraphNode("shared/data.json"), false);
  assert.equal(isTestFile("test/a.test.ts"), true);
  assert.equal(isTestFile("test/fixture.cases.ts"), false);
  assert.equal(isTestFile("test/support/a.test.ts"), true);
});

void test("a test that recurses an ancestor directory is selected for a nested change", () => {
  const { files, sources } = tree({
    "client/board/cards.tsx": "export const cards = 1;",
    "test/recurse.test.ts": "const dirs = [join(root, 'client')];\n",
    "test/nested-only.test.ts": "const dirs = [join(root, 'client/board')];\n",
    "test/lookalike.test.ts": "const dirs = [join(root, 'clientele')];\n",
  });
  const result = selectAffected({ changed: ["client/board/cards.tsx"], files, sources });
  assert.deepEqual(selected(result), ["test/nested-only.test.ts", "test/recurse.test.ts"]);
  assert.deepEqual(result.tests.find((entry) => entry.file === "test/recurse.test.ts")?.reasons, [
    "reads directory client",
  ]);
});

void test("within the cap a direct importer outranks a chain through test helpers", () => {
  const { files, sources } = tree({
    "shared/x.ts": "export const x = 1;",
    "test/support/uses-x.ts": "import { x } from '../../shared/x';\nexport const h = x;",
    "test/a-via-helper.test.ts": "import { h } from './support/uses-x';\n",
    "test/z-direct.test.ts": "import { x } from '../shared/x';\n",
  });
  const result = selectAffected({ changed: ["shared/x.ts"], files, sources, max: 1 });
  assert.deepEqual(selected(result), ["test/z-direct.test.ts"]);
  assert.deepEqual(
    result.deferred.map((entry) => entry.file),
    ["test/a-via-helper.test.ts"],
  );
});

void test("a documentation change does not select tests that only walk docs/", () => {
  const { files, sources } = tree({
    "test/docs-walk.test.ts": "const root = join(here, 'docs');\n",
    "test/names-doc.test.ts": "const vision = 'knowledge/vision.md';\n",
  });
  assert.deepEqual(
    selected(selectAffected({ changed: ["docs/knowledge/vision.md"], files, sources })),
    ["test/names-doc.test.ts"],
  );
});

void test("a changed test file does not select tests that only walk test/", () => {
  const { files, sources } = tree({
    "test/edited.test.ts": "export {};",
    "test/test-walk.test.ts": "const root = join(here, '..', 'test');\n",
  });
  assert.deepEqual(selected(selectAffected({ changed: ["test/edited.test.ts"], files, sources })), [
    "test/edited.test.ts",
  ]);
});

void test("a test that loads a production entry by its literal path is selected for a change inside the entry", () => {
  const { files, sources } = tree({
    "client/child.tsx": "export const child = 1;",
    "client/screen.tsx": "import { child } from './child';\nexport const screen = child;",
    "client/other.tsx": "export const other = 1;",
    "test/bundles.test.ts": "const entry = new URL('../client/screen.tsx', import.meta.url);\n",
    "test/unrelated.test.ts": "const entry = new URL('../client/other.tsx', import.meta.url);\n",
  });
  const result = selectAffected({ changed: ["client/child.tsx"], files, sources });
  assert.deepEqual(selected(result), ["test/bundles.test.ts"]);
  assert.deepEqual(result.tests[0]?.reasons, ["bundles client/screen.tsx → client/child.tsx"]);
});

void test("a bundled entry written into a template string or loaded dynamically is selected", () => {
  const { files, sources } = tree({
    "client/child.tsx": "export const child = 1;",
    "client/screen.tsx": "import { child } from './child';\nexport const screen = child;",
    "test/template.test.ts": 'const contents = `export * from "../client/screen.tsx";`;\n',
    "test/dynamic.test.ts": "const screen = await import('../client/screen');\n",
  });
  assert.deepEqual(selected(selectAffected({ changed: ["client/child.tsx"], files, sources })), [
    "test/dynamic.test.ts",
    "test/template.test.ts",
  ]);
});

void test("client changes select tests that build the board through the builder", () => {
  const { files, sources } = tree({
    "client/child.tsx": "export const child = 1;",
    "client/web/engine-index.tsx": "import { child } from '../child';",
    "scripts/build-web.mjs": "const entry = 'client/web/engine-index.tsx';",
    "test/support/board.mjs": "import { buildEngineBoard } from '../../scripts/build-web.mjs';",
    "test/board.test.ts": "import './support/board.mjs';",
    "test/dynamic.test.ts": "await import('../scripts/build-web.mjs');",
    "test/unrelated.test.ts": "import '../client/child';",
  });
  const result = selectAffected({ changed: ["client/child.tsx"], files, sources });
  assert.deepEqual(selected(result), [
    "test/board.test.ts",
    "test/dynamic.test.ts",
    "test/unrelated.test.ts",
  ]);
  assert.ok(
    result.tests
      .find((entry) => entry.file === "test/board.test.ts")
      ?.reasons.some((reason) => reason.startsWith("bundles scripts/build-web.mjs")),
  );
});

void test("a static import of a production entry does not select a test: the hub rule holds for bundled entries too", () => {
  const { files, sources } = tree({
    "client/child.tsx": "export const child = 1;",
    "client/screen.tsx": "import { child } from './child';\nexport const screen = child;",
    "test/static.test.ts": "import { screen } from '../client/screen';\n",
    "test/type-only.test.ts": "type Screen = typeof import('../client/screen');\n",
  });
  assert.deepEqual(selectAffected({ changed: ["client/child.tsx"], files, sources }).tests, []);
});

void test("the nearest bundled entry names the reason, and a test is selected once", () => {
  const { files, sources } = tree({
    "client/child.tsx": "export const child = 1;",
    "client/leaf.tsx": "import { child } from './child';\nexport const leaf = child;",
    "client/screen.tsx": "import { leaf } from './leaf';\nexport const screen = leaf;",
    "test/both.test.ts":
      "const a = new URL('../client/screen.tsx', import.meta.url);\nconst b = new URL('../client/leaf.tsx', import.meta.url);\n",
  });
  const result = selectAffected({ changed: ["client/child.tsx"], files, sources });
  assert.deepEqual(selected(result), ["test/both.test.ts"]);
  assert.deepEqual(result.tests[0]?.reasons, ["bundles client/leaf.tsx → client/child.tsx"]);
});

// The committed-head gate reads real repositories: the selector's own git, in a
// fresh temporary directory per fixture, with a synthetic identity.

const selector = fileURLToPath(new URL("../scripts/test-affected.mjs", import.meta.url));

/** The environment with the caller's git repository pointers removed, so a fixture never reads this checkout. */
function fixtureEnv(): NodeJS.ProcessEnv {
  const env = { ...process.env };
  delete env.GIT_DIR;
  delete env.GIT_WORK_TREE;
  delete env.GIT_INDEX_FILE;
  return env;
}

function git(dir: string, ...args: string[]): string {
  const result = spawnSync(
    "git",
    [
      "-c",
      "user.name=Fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "-c",
      "commit.gpgsign=false",
      ...args,
    ],
    { cwd: dir, encoding: "utf8", env: fixtureEnv() },
  );
  if (result.status !== 0) throw new Error(`git ${args.join(" ")} failed: ${result.stderr}`);
  return result.stdout.trim();
}

function commit(dir: string, message: string, files: Record<string, string>): string {
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(dir, path)), { recursive: true });
    writeFileSync(join(dir, path), text);
  }
  git(dir, "add", "-A");
  git(dir, "commit", "-q", "-m", message);
  return git(dir, "rev-parse", "HEAD");
}

/**
 * Three revisions of one repository. `test/a.test.ts` has the same path at every
 * revision but different contents: it imports `shared/x` at `base` and `old`, and not
 * at `head`, which the checkout is at. Each revision lists it as an active test.
 */
function withHistory(
  check: (repo: { dir: string; base: string; old: string; head: string }) => void,
) {
  const dir = mkdtempSync(join(tmpdir(), "test-affected-run-"));
  try {
    git(dir, "init", "-q", "-b", "main");
    const base = commit(dir, "base", {
      "shared/x.ts": "export const x = 1;\n",
      "test/a.test.ts": "import { x } from '../shared/x';\n",
      "docs/notes.md": "# Notes\n",
      "scripts/active-tests.json": '["test/a.test.ts"]\n',
    });
    const old = commit(dir, "old", { "shared/x.ts": "export const x = 2;\n" });
    const head = commit(dir, "head", { "test/a.test.ts": "export {};\n" });
    check({ dir, base, old, head });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function runSelector(dir: string, args: string[]) {
  const result = spawnSync(process.execPath, [selector, ...args], {
    cwd: dir,
    encoding: "utf8",
    env: fixtureEnv(),
  });
  return { status: result.status, out: result.stdout, err: result.stderr };
}

void test("committedRunProblem refuses a head that is not the checkout, though the test path is the same at both", () => {
  withHistory(({ dir, old }) => {
    assert.match(committedRunProblem(old, { cwd: dir }) ?? "", /check out [0-9a-f]+ first/);
  });
});

void test("committedRunProblem accepts every ref that names the checkout HEAD", () => {
  withHistory(({ dir, head }) => {
    for (const ref of ["HEAD", "main", "refs/heads/main", head, head.slice(0, 10)]) {
      assert.equal(committedRunProblem(ref, { cwd: dir }), null, ref);
    }
  });
});

void test("committedRunProblem refuses staged and unstaged tracked edits, and ignores untracked files", () => {
  withHistory(({ dir }) => {
    writeFileSync(join(dir, "shared/x.ts"), "export const x = 3;\n");
    assert.match(committedRunProblem("HEAD", { cwd: dir }) ?? "", /tracked files differ/);
    git(dir, "add", "shared/x.ts");
    assert.match(committedRunProblem("HEAD", { cwd: dir }) ?? "", /tracked files differ/);
    git(dir, "reset", "-q", "--hard");
    writeFileSync(join(dir, "scratch.txt"), "untracked\n");
    assert.equal(committedRunProblem("HEAD", { cwd: dir }), null);
  });
});

void test("committedRunProblem refuses edits that git status hides behind assume-unchanged or skip-worktree", () => {
  withHistory(({ dir }) => {
    git(dir, "update-index", "--assume-unchanged", "shared/x.ts");
    git(dir, "update-index", "--skip-worktree", "test/a.test.ts");
    writeFileSync(join(dir, "shared/x.ts"), "export const x = 3;\n");
    writeFileSync(join(dir, "test/a.test.ts"), "export const hidden = 1;\n");
    // Both edits are invisible to `git status`, which is why the flags themselves are refused.
    assert.equal(git(dir, "status", "--porcelain", "--untracked-files=no"), "");
    assert.match(
      committedRunProblem("HEAD", { cwd: dir }) ?? "",
      /2 tracked file\(s\) are marked assume-unchanged or skip-worktree/,
    );
    const result = runSelector(dir, ["HEAD~1", "--run"]);
    assert.equal(result.status, 2);
    assert.match(result.err, /assume-unchanged or skip-worktree/);
  });
});

void test("committedRunProblem refuses a ref that names no commit", () => {
  withHistory(({ dir }) => {
    assert.match(committedRunProblem("no-such-ref", { cwd: dir }) ?? "", /does not name a commit/);
  });
});

void test("the read-only selection reads an arbitrary ref and still warns about uncommitted changes", () => {
  withHistory(({ dir, base, old }) => {
    writeFileSync(join(dir, "docs/notes.md"), "# Notes, edited\n");
    const result = runSelector(dir, [base, `--head=${old}`]);
    assert.equal(result.status, 0, result.err);
    assert.match(result.out, /test\/a\.test\.ts  ← test\/a\.test\.ts → shared\/x\.ts/);
    assert.match(result.out, /uncommitted changes are not selected/);
  });
});

void test("the selection reads the graph at --head, so the same test path selects differently per revision", () => {
  withHistory(({ dir, base, old }) => {
    const atOld = runSelector(dir, [base, "--paths=shared/x.ts", `--head=${old}`]);
    assert.equal(atOld.status, 0, atOld.err);
    assert.match(atOld.out, /test\/a\.test\.ts  ← test\/a\.test\.ts → shared\/x\.ts/);
    const atCheckout = runSelector(dir, [base, "--paths=shared/x.ts"]);
    assert.equal(atCheckout.status, 0, atCheckout.err);
    assert.match(atCheckout.out, /0 test file\(s\) affected/);
  });
});

void test("--run refuses a head that is not the checkout before it selects or runs anything", () => {
  withHistory(({ dir, base, old }) => {
    const result = runSelector(dir, [base, "--run", `--head=${old}`]);
    assert.equal(result.status, 2);
    assert.match(result.err, /refusing --run: /);
    assert.equal(result.out, "");
  });
});

void test("--run refuses tracked edits even when --paths replaces the diff", () => {
  withHistory(({ dir, base }) => {
    writeFileSync(join(dir, "docs/notes.md"), "# Notes, edited\n");
    const result = runSelector(dir, [base, "--run", "--paths=docs/notes.md"]);
    assert.equal(result.status, 2);
    assert.match(result.err, /tracked files differ/);
  });
});

void test("--run on a clean checkout at the head reports an empty selection and runs nothing", () => {
  withHistory(({ dir, base }) => {
    const result = runSelector(dir, [base, "--run", "--paths=docs/notes.md"]);
    assert.equal(result.status, 0, result.err);
    assert.match(result.out, /0 test file\(s\) affected/);
    assert.doesNotMatch(result.out, /tracked files differ|refusing/);
  });
});

void test("a scripts test is a test: a changed scripts module selects the scripts test that imports it", () => {
  const result = selectAffected({
    changed: ["scripts/tool.mjs"],
    files: new Set(["scripts/tool.mjs", "scripts/tool.test.mjs", "scripts/other.test.mjs"]),
    sources: new Map([
      ["scripts/tool.mjs", "export const tool = 1;"],
      ["scripts/tool.test.mjs", "import { tool } from './tool.mjs';"],
      ["scripts/other.test.mjs", "export const other = 2;"],
    ]),
  });
  assert.deepEqual(selected(result), ["scripts/tool.test.mjs"]);
  assert.equal(isTestFile("scripts/tool.test.mjs"), true);
  assert.equal(isTestFile("scripts/tool.mjs"), false);
});

void test("a board flow is named when a change reaches the bundled board, and only then", () => {
  const files = new Set([
    "client/x.tsx",
    "hosts/y.ts",
    "test/support/mounted-rust-task.mjs",
    "test/support/mounted-lane-outcomes.mjs",
  ]);
  const sources = new Map([
    ["client/x.tsx", "export const x = 1;"],
    ["hosts/y.ts", "export const y = 1;"],
    ["test/support/mounted-rust-task.mjs", ""],
    ["test/support/mounted-lane-outcomes.mjs", ""],
  ]);
  const bundle = selectAffected({ changed: ["client/x.tsx"], files, sources });
  assert.deepEqual(
    bundle.flows.map((flow) => flow.file),
    ["test/support/mounted-lane-outcomes.mjs", "test/support/mounted-rust-task.mjs"],
  );
  assert.deepEqual(bundle.flows[0]?.reasons, ["board bundle client/x.tsx"]);

  const unrelated = selectAffected({ changed: ["hosts/y.ts"], files, sources });
  assert.deepEqual(unrelated.flows, []);

  const flow = selectAffected({
    changed: ["test/support/mounted-rust-task.mjs"],
    files,
    sources,
  });
  assert.deepEqual(
    flow.flows.map((entry) => entry.file),
    ["test/support/mounted-rust-task.mjs"],
  );
  assert.deepEqual(flow.flows[0]?.reasons, ["changed flow"]);
  assert.equal(isTestFile("test/support/mounted-rust-task.mjs"), false);
});

void test("an unrecognised option is refused rather than read as a clean, empty run", () => {
  withHistory(({ dir, base }) => {
    const result = runSelector(dir, [base, "--rnu"]);
    assert.equal(result.status, 2);
    assert.match(result.err, /unknown or extra argument --rnu/);
  });
});
