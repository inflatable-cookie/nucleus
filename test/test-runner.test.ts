import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  writeFileSync,
} from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import assert from "node:assert/strict";
import activeTests from "../scripts/active-tests.json";
import { selectTestFiles, splitRunnerArgs, testRunnerArgs } from "../scripts/run-tests";
import { testEnvironmentImport } from "../scripts/test-runner-flags.mjs";
import durations, { durationReporterArgs } from "../scripts/duration-reporter.mjs";
void test("the default TypeScript suite retains board coverage", () => {
  const files = selectTestFiles(
    [],
    activeTests.map((file) => file.slice("test/".length)),
  );
  assert.equal(new Set(files).size, activeTests.length);
  const onDisk = readdirSync("test", { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith(".test.ts"))
    .map((entry) => join(entry.parentPath, entry.name))
    .sort();
  assert.deepEqual([...activeTests].sort(), onDisk);
  assert.ok(files.every(existsSync));
  for (const retained of [
    "rust-board-adapter-settings",
    "rust-board-adapter-planning",
    "inbox-board",
    "board-card-ui",
  ]) {
    assert.ok(files.includes(`test/${retained}.test.ts`));
  }
  for (const retired of ["active-passes", "main-channel", "t3-install", "nucleus-install"]) {
    assert.ok(!files.includes(`test/${retired}.test.ts`));
  }
});

void test("npm test uses explicitly supplied files without expanding the suite", () => {
  assert.deepEqual(
    selectTestFiles(["test/selected.test.ts"], ["alpha.test.ts", "selected.test.ts"]),
    ["test/selected.test.ts"],
  );
});

void test("npm test orders measured files longest first and unknown files alphabetically", () => {
  assert.deepEqual(
    selectTestFiles(
      [],
      ["z.test.ts", "board-card-ui.test.ts", "settings-pool.test.ts", "notes.md", "a.test.ts"],
    ),
    [
      "test/settings-pool.test.ts",
      "test/board-card-ui.test.ts",
      "test/a.test.ts",
      "test/z.test.ts",
    ],
  );
});

void test("the unit runner keeps its board shape, then options, then the selected files", () => {
  assert.deepEqual(
    testRunnerArgs(["--test-skip-pattern=sentinel"], ["test/a.test.ts"], ["--test-reporter=tap"]),
    [
      "--test",
      "--test-concurrency=6",
      "--test-timeout=120000",
      "--test-force-exit",
      testEnvironmentImport,
      "--test-reporter=tap",
      "--test-skip-pattern=sentinel",
      "test/a.test.ts",
    ],
  );
});

void test("the runner split separates options from files and keeps an option with its value", () => {
  assert.deepEqual(splitRunnerArgs([]), { options: [], requestedFiles: [] });
  assert.deepEqual(splitRunnerArgs(["test/a.test.ts", "--test-skip-pattern=sentinel"]), {
    options: ["--test-skip-pattern=sentinel"],
    requestedFiles: ["test/a.test.ts"],
  });
  assert.deepEqual(splitRunnerArgs(["--test-name-pattern", "steady state", "test/a.test.ts"]), {
    options: ["--test-name-pattern", "steady state"],
    requestedFiles: ["test/a.test.ts"],
  });
  assert.deepEqual(
    splitRunnerArgs(["--test-skip-pattern=sentinel body", "test/space name.test.ts"]),
    {
      options: ["--test-skip-pattern=sentinel body"],
      requestedFiles: ["test/space name.test.ts"],
    },
  );
  // An explicit separator is the shell convention: everything after it is a file.
  assert.deepEqual(splitRunnerArgs(["--", "--test-skip-pattern=x"]), {
    options: [],
    requestedFiles: ["--test-skip-pattern=x"],
  });
});

const runnerScript = fileURLToPath(new URL("../scripts/run-tests.ts", import.meta.url));

/** A bounded fixture whose files write a marker from their test body. */
function unitFixture() {
  const root = mkdtempSync(join(tmpdir(), "unit-runner-"));
  mkdirSync(join(root, "test"));
  function file(name: string, testName: string, marker: string, fail = false) {
    writeFileSync(
      join(root, "test", name),
      [
        "import { test } from 'node:test';",
        "import { writeFileSync } from 'node:fs';",
        `test(${JSON.stringify(testName)}, () => {`,
        `  writeFileSync(${JSON.stringify(join(root, marker))}, ${JSON.stringify(testName)});`,
        ...(fail ? ["  throw new Error('fixture failure');"] : []),
        "});",
        "",
      ].join("\n"),
    );
  }
  file("sentinel.test.mjs", "sentinel body", "sentinel-ran.txt");
  file("other.test.mjs", "other body", "other-ran.txt");
  file("space sentinel.test.mjs", "space body", "space-ran.txt");
  file("failing.test.mjs", "failing body", "failing-ran.txt", true);
  return root;
}

function runUnitSelector(root: string, args: string[], overrides: NodeJS.ProcessEnv = {}) {
  // The outer file runs under `node --test`, which marks its children with
  // NODE_TEST_CONTEXT; the selector must start its own run, not inherit the
  // outer one's recursion guard.
  const env = { ...process.env, ...overrides };
  delete env.NODE_TEST_CONTEXT;
  return spawnSync(
    process.execPath,
    [createRequire(import.meta.url).resolve("tsx/cli"), runnerScript, ...args],
    { cwd: root, encoding: "utf8", timeout: 60_000, env },
  );
}

void test("the preload requires a temporary root and leaves configured storage intact", () => {
  const root = unitFixture();
  const output = join(root, "environment.json");
  writeFileSync(
    join(root, "test", "environment.test.mjs"),
    [
      "import { test } from 'node:test';",
      "import { writeFileSync } from 'node:fs';",
      `test('environment', () => writeFileSync(${JSON.stringify(output)}, JSON.stringify({ home: process.env.NUCLEUS_DATA_HOME, work: process.env.NUCLEUS_WORK_ROOT })));`,
    ].join("\n"),
  );
  const env = { NUCLEUS_DATA_HOME: join(root, "data"), NUCLEUS_WORK_ROOT: join(root, "work") };
  const result = runUnitSelector(root, ["test/environment.test.mjs"], env);
  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
  assert.deepEqual(JSON.parse(readFileSync(output, "utf8")), {
    home: env.NUCLEUS_DATA_HOME,
    work: env.NUCLEUS_WORK_ROOT,
  });
  const missingEnv: NodeJS.ProcessEnv = { ...process.env, ...env, TMPDIR: join(root, "missing") };
  delete missingEnv.NODE_TEST_CONTEXT;
  const missing = spawnSync(
    process.execPath,
    ["--test", testEnvironmentImport, "test/environment.test.mjs"],
    {
      cwd: root,
      encoding: "utf8",
      env: missingEnv,
    },
  );
  assert.notEqual(missing.status, 0);
  assert.match(`${missing.stdout}${missing.stderr}`, /Tests require an existing absolute TMPDIR/);
});

void test("the unit selector transports a requested option instead of running the fixture it excludes", () => {
  const root = unitFixture();
  const result = runUnitSelector(root, [
    "test/space sentinel.test.mjs",
    "test/sentinel.test.mjs",
    "--test-skip-pattern=sentinel body",
  ]);
  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
  assert.equal(
    existsSync(join(root, "space-ran.txt")),
    true,
    "a requested path with a space still runs",
  );
  assert.equal(
    existsSync(join(root, "sentinel-ran.txt")),
    false,
    "the excluded test body does not run",
  );
  assert.equal(
    existsSync(join(root, "other-ran.txt")),
    false,
    "an unrequested file stays out of the run",
  );
});

void test("an option and its separate value reach node in that order", () => {
  const root = unitFixture();
  const result = runUnitSelector(root, [
    "--test-name-pattern",
    "sentinel body",
    "test/sentinel.test.mjs",
    "test/other.test.mjs",
  ]);
  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
  assert.equal(existsSync(join(root, "sentinel-ran.txt")), true, "the named test runs");
  assert.equal(
    existsSync(join(root, "other-ran.txt")),
    false,
    "the unselected test body does not run",
  );
});

void test("an unknown option fails the run instead of being ignored", () => {
  const root = unitFixture();
  const result = runUnitSelector(root, ["test/other.test.mjs", "--not-a-node-option"]);
  assert.notEqual(result.status, 0, "an unrecognized option is not a pass");
  assert.match(`${result.stdout}${result.stderr}`, /bad option: --not-a-node-option/);
  assert.equal(
    existsSync(join(root, "other-ran.txt")),
    false,
    "a rejected invocation runs nothing",
  );
});

void test("a failing selected file still fails the selector run", () => {
  const root = unitFixture();
  writeFileSync(
    join(root, "test", "todo.test.mjs"),
    [
      "import { test } from 'node:test';",
      "test('tracked todo', { todo: 'known issue' }, () => { throw new Error('fixture failure'); });",
    ].join("\n"),
  );
  const result = runUnitSelector(root, ["test/failing.test.mjs", "test/todo.test.mjs"]);
  assert.equal(result.status, 1, `${result.stdout}${result.stderr}`);
  assert.equal(existsSync(join(root, "failing-ran.txt")), true);
  const output = `${result.stdout}${result.stderr}`;
  assert.match(output, /Test failure summary \(1\)/);
  assert.match(output, /failing\.test\.mjs: failing body/);
  const summaryPath = output.match(/Failure summary file: (.+)$/m)?.[1];
  assert.ok(summaryPath, "the failure summary is saved as a scratch artifact");
  const summary = readFileSync(summaryPath, "utf8");
  assert.match(summary, /Test failure summary \(1\)/);
  assert.match(summary, /failing\.test\.mjs: failing body/);
  assert.doesNotMatch(summary, /todo\.test\.mjs|tracked todo/);
});

void test("a sharded failure summary names the runnable shard", () => {
  const root = unitFixture();
  writeFileSync(
    join(root, "test", "sharded-helper.mjs"),
    [
      "import { test } from 'node:test';",
      "export function register() { test('sharded failure', () => { throw Error('fixture failure'); }); }",
    ].join("\n"),
  );
  writeFileSync(
    join(root, "test", "family-2.test.mjs"),
    "import { register } from './sharded-helper.mjs'; register();\n",
  );
  const result = runUnitSelector(root, ["test/family-2.test.mjs"]);
  assert.equal(result.status, 1, `${result.stdout}${result.stderr}`);
  const path = `${result.stdout}${result.stderr}`.match(/Failure summary file: (.+)$/m)?.[1];
  assert.ok(path);
  const summary = readFileSync(path, "utf8");
  assert.match(summary, /test\/family-2\.test\.mjs: sharded failure/);
  assert.doesNotMatch(summary, /sharded-helper\.mjs/);
});

void test("QA keeps the console reporter on stdout and gives the duration reporter no destination that can fail", () => {
  for (const tty of [true, false]) {
    const args = durationReporterArgs(tty);
    assert.deepEqual(
      args.filter((arg) => arg.startsWith("--test-reporter-destination=")),
      ["--test-reporter-destination=stdout", "--test-reporter-destination=/dev/null"],
    );
    assert.equal(args[0], `--test-reporter=${tty ? "spec" : "tap"}`);
    assert.match(args[2] ?? "", /duration-reporter\.mjs$/);
  }
});

void test("the duration table lists each file once, slowest first, with failures marked and the lane total", async () => {
  const cwd = process.cwd();
  async function* events() {
    yield {
      type: "test:complete",
      data: {
        file: `${cwd}/test/a.test.ts`,
        nesting: 0,
        name: "a case",
        details: { duration_ms: 9000 },
      },
    };
    yield {
      type: "test:complete",
      data: {
        file: `${cwd}/test/a.test.ts`,
        nesting: 0,
        name: "test/a.test.ts",
        details: { duration_ms: 1500 },
      },
    };
    yield {
      type: "test:complete",
      data: {
        file: `${cwd}/test/b.test.ts`,
        nesting: 0,
        name: "test/b.test.ts",
        details: { duration_ms: 4200, error: new Error("x") },
      },
    };
    yield {
      type: "test:summary",
      data: { file: `${cwd}/test/b.test.ts`, duration_ms: 4100 },
    };
    yield { type: "test:summary", data: { duration_ms: 5000 } };
  }
  const file = join(mkdtempSync(join(tmpdir(), "qa-durations-")), "table.txt");
  const previous = process.env.QUEUE_QA_DURATIONS_FILE;
  process.env.QUEUE_QA_DURATIONS_FILE = file;
  try {
    for await (const chunk of durations(events()))
      assert.fail(`the reporter yields nothing to Node: ${chunk}`);
  } finally {
    if (previous === undefined) delete process.env.QUEUE_QA_DURATIONS_FILE;
    else process.env.QUEUE_QA_DURATIONS_FILE = previous;
  }
  const lines = readFileSync(file, "utf8").trim().split("\n");
  assert.match(lines[0] ?? "", /^qa-durations: \S+ lane, 2 files, 5\.0 s wall$/);
  assert.match(lines[1] ?? "", /4\.2 s  test\/b\.test\.ts  \(failed\)$/);
  assert.match(lines[2] ?? "", /1\.5 s  test\/a\.test\.ts$/);
  assert.equal(lines.length, 3);
});

void test("an unwritable duration file never fails the reporter", async () => {
  const previous = process.env.QUEUE_QA_DURATIONS_FILE;
  process.env.QUEUE_QA_DURATIONS_FILE = "/nonexistent-dir/qa-durations/table.txt";
  async function* none() {}
  try {
    for await (const _ of durations(none())) void _;
  } finally {
    if (previous === undefined) delete process.env.QUEUE_QA_DURATIONS_FILE;
    else process.env.QUEUE_QA_DURATIONS_FILE = previous;
  }
});
