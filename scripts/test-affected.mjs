// `effigy test:affected [base] [--run] [--head=<ref>]`: the test files a change can affect.
//
// The selection is the tests near a change, read from one git ref (default HEAD,
// so committed work only): tests that import a changed file directly or through
// the test tree's own helpers and shard case files, plus a path-literal rule for
// tests that reach a file without importing it (spawned entries, files read by
// path). The import walk never passes through production modules: following hubs
// such as the engine or the store reached ~92% of the suite, so every core task
// ran a full suite in all but name (Tom, 2026-11-18: "we need to avoid slamming
// the machine with concurrent large test runs"). The transitive sweep is milestone
// QA's job. A production module a test loads by a literal path (a bundled entry, a
// dynamic import) is the exception: when such a module reaches the change through
// production importers, the test is selected as "bundles". Static imports never
// count, so the hub rule holds. At most MAX_AFFECTED files run, nearest first; the
// rest are listed as deferred to milestone QA. A change the graph cannot place is
// listed as unmapped. Pure selection (selectAffected) takes plain maps so the
// fixture tests need no git; the CLI reads the ref through git. `--run` runs npm
// against the checkout, so it refuses unless `--head` is the checkout's HEAD and no
// tracked file differs from it (see committedRunProblem).
import { spawnSync } from "node:child_process";
import { posix, resolve } from "node:path";
import ts from "typescript";
import { importEdges } from "./check-folder-imports.mjs";
import activeTests from "./active-tests.json" with { type: "json" };

/** Trees whose code is parsed for import edges. Root entry files are listed separately. */
const GRAPH_ROOTS = ["core", "service", "hosts", "shared", "client", "bin", "scripts", "test"];
const CODE = /\.(?:ts|tsx|mts|cts|mjs|cjs|js|jsx)$/;
const ACTIVE_TESTS_PATH = "scripts/active-tests.json";
const TEST = /^test\/(?:[^/]+\/)*[^/]+\.test\.ts$/;
/** Emitted-JavaScript specifiers resolve to their TypeScript sources first. */
const EMITTED = {
  ".js": [".ts", ".tsx", ".d.ts"],
  ".jsx": [".tsx"],
  ".mjs": [".mts", ".d.mts"],
  ".cjs": [".cts", ".d.cts"],
};
const EXTENSIONS = [
  ".ts",
  ".tsx",
  ".mts",
  ".cts",
  ".mjs",
  ".cjs",
  ".js",
  ".jsx",
  ".d.mts",
  ".d.ts",
  ".d.cts",
  ".json",
];
/** Changed paths that are documentation: checked by `effigy qa:docs`, not by tests. */
const DOCS = /\.md$|^(?:docs|skills|changelog\.d)\//;
/** Node tests under scripts/ run through `release:test`, outside `npm test`; the selector still names them. */
const SCRIPT_TEST = /^scripts\/[^/]+\.test\.mjs$/;
/** Board flows that nucleus-service's Rust tests spawn by literal path against a mounted board. */
const MOUNTED_FLOW = /^test\/support\/mounted-[^/]+\.mjs$/;
/** Changes that reach the mounted board: the board is bundled from the client, shared and builder sources. */
const BOARD_BUNDLE = /^(?:client|shared)\/|^scripts\/build-web\.mjs$/;

/** The most test files one affected run starts; the rest are deferred to milestone QA. */
export const MAX_AFFECTED = 60;
/** Nearest first: a changed test, an importer, a test naming the path, a bundled entry, a directory walk. */
const TIERS = ["changed test", "imports", "names", "bundles", "reads directory"];

export function isGraphNode(path) {
  return CODE.test(path) && GRAPH_ROOTS.some((root) => path.startsWith(`${root}/`));
}

export function isTestFile(path) {
  return TEST.test(path) || SCRIPT_TEST.test(path);
}

/** A declaration's implementation file: editing `x.d.mts` changes what imports `x.mjs`. */
function implementationsOf(path) {
  const declared = path.match(/^(.*)\.d\.(mts|ts)$/);
  if (!declared) return [path];
  return declared[2] === "mts"
    ? [path, `${declared[1]}.mjs`, `${declared[1]}.mts`]
    : [path, `${declared[1]}.ts`, `${declared[1]}.tsx`];
}

/**
 * The repository file a relative specifier names, or null. Bare specifiers are
 * packages; `known` holds every path that exists at the ref plus the changed paths.
 */
export function resolveLocal(known, from, specifier) {
  if (!specifier.startsWith(".")) return null;
  const base = posix.normalize(posix.join(posix.dirname(from), specifier));
  const candidates = [base];
  const emitted = base.match(/\.(js|jsx|mjs|cjs)$/);
  if (emitted) {
    const stem = base.slice(0, -emitted[0].length);
    candidates.push(...EMITTED[emitted[0]].map((ext) => stem + ext));
  }
  candidates.push(
    ...EXTENSIONS.map((ext) => base + ext),
    ...EXTENSIONS.map((ext) => `${base}/index${ext}`),
  );
  return candidates.find((path) => known.has(path)) ?? null;
}

/** The names a test may spell a path with: suffixes of two or more segments, with or without the extension. */
function pathNames(path) {
  const segments = path.split("/");
  return segments
    .slice(0, -1)
    .map((_, index) => segments.slice(index).join("/"))
    .flatMap((name) => [name, name.replace(/\.[^/.]+$/, "")]);
}

/** Every suffix of two or more segments that a text spells out, so `'../client/x.tsx'` spells `client/x.tsx`. */
function spelledPaths(text) {
  const spelled = new Set();
  for (const [token] of text.matchAll(/[\w@./-]+/g)) {
    const segments = token.split("/");
    for (let index = 0; index < segments.length - 1; index++)
      spelled.add(segments.slice(index).join("/"));
  }
  return spelled;
}

/**
 * A module's text with its static module references blanked: imports, re-exports,
 * `require` and `import type` references the import walk already follows. What
 * remains is what the module loads at run time: a literal string, a dynamic
 * `import()`, or a bundled entry written into a template.
 */
export function runtimeText(path, text) {
  const file = ts.createSourceFile(path, text, ts.ScriptTarget.Latest, true);
  const cuts = [];
  const visit = (node) => {
    const isStatic =
      ((ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) && node.moduleSpecifier) ||
      (ts.isImportEqualsDeclaration(node) && ts.isExternalModuleReference(node.moduleReference)) ||
      ts.isImportTypeNode(node) ||
      (ts.isCallExpression(node) &&
        ts.isIdentifier(node.expression) &&
        node.expression.text === "require");
    if (isStatic) cuts.push([node.getStart(file), node.end]);
    else ts.forEachChild(node, visit);
  };
  visit(file);
  let out = "";
  let position = 0;
  for (const [start, end] of cuts) {
    out += text.slice(position, start) + " ".repeat(end - start);
    position = end;
  }
  return out + text.slice(position);
}

/**
 * @param {object} input
 * @param {string[]} input.changed repository-relative paths changed against the base
 * @param {Set<string>} input.files every path that exists at the ref
 * @param {Map<string, string>} input.sources text of each graph node (code under the roots)
 * @param {Iterable<string>} [input.testFiles] test entries eligible to run
 * @param {number} [input.max] the most files to select (default MAX_AFFECTED)
 * @returns {{ tests: { file: string, reasons: string[] }[], deferred: { file: string, reasons: string[] }[], flows: { file: string, reasons: string[] }[], unmapped: string[] }}
 */
export function selectAffected({ changed, files, sources, testFiles = files, max = MAX_AFFECTED }) {
  const known = new Set([...files, ...changed]);
  const importers = new Map();
  const imports = new Map();
  for (const [from, text] of sources) {
    const targets = new Set();
    for (const specifier of importEdges(from, text)) {
      const target = resolveLocal(known, from, specifier);
      if (!target || target === from) continue;
      targets.add(target);
      if (!importers.has(target)) importers.set(target, new Set());
      importers.get(target).add(from);
    }
    // The board builder passes its entry to esbuild instead of importing it.
    if (from === "scripts/build-web.mjs" && known.has("client/web/engine-index.tsx")) {
      const entry = "client/web/engine-index.tsx";
      targets.add(entry);
      if (!importers.has(entry)) importers.set(entry, new Set());
      importers.get(entry).add(from);
    }
    imports.set(from, targets);
  }

  const tests = new Set(
    [...testFiles, ...[...files].filter((path) => SCRIPT_TEST.test(path))]
      .filter((path) => isTestFile(path) && files.has(path))
      .sort(),
  );
  // A test's own text plus the test-tree helpers it reaches, where paths can be named.
  const reached = new Map(
    [...tests].map((test) => {
      const seen = new Set([test]);
      const queue = [test];
      while (queue.length) {
        const node = queue.shift();
        for (const next of imports.get(node) ?? []) {
          if (!seen.has(next) && next.startsWith("test/") && sources.has(next)) {
            seen.add(next);
            queue.push(next);
          }
        }
      }
      return [test, [...seen]];
    }),
  );
  const runtimes = new Map();
  const runtimeOf = (path) => {
    if (!runtimes.has(path)) runtimes.set(path, runtimeText(path, sources.get(path) ?? ""));
    return runtimes.get(path);
  };
  const scope = new Map(
    [...reached].map(([test, paths]) => [
      test,
      paths.map((path) => sources.get(path) ?? "").join("\n"),
    ]),
  );
  // The paths each test's scope loads at run time, not the static imports it declares.
  const loaded = new Map(
    [...reached].map(([test, paths]) => [
      test,
      new Set([
        ...spelledPaths(paths.map((path) => runtimeOf(path)).join("\n")),
        ...(paths.some((path) => imports.get(path)?.has("scripts/build-web.mjs"))
          ? pathNames("scripts/build-web.mjs")
          : []),
      ]),
    ]),
  );

  const reasons = new Map();
  const tier = new Map();
  const depth = new Map();
  const add = (test, reason, kind, hops = 0) => {
    if (!reasons.has(test)) reasons.set(test, []);
    const list = reasons.get(test);
    if (!list.includes(reason)) list.push(reason);
    const rank = TIERS.indexOf(kind);
    if (!tier.has(test) || rank < tier.get(test)) tier.set(test, rank);
    if (hops && (!depth.has(test) || hops < depth.get(test))) depth.set(test, hops);
  };
  const unmapped = [];

  for (const path of changed) {
    if (tests.has(path)) add(path, "changed test", "changed test");
    let graphReached = false;
    for (const start of implementationsOf(path)) {
      // Breadth-first over importers, but only through the test tree (helpers and
      // shard case files): a production importer ends the walk, so a hub module
      // never pulls in every test that reaches it.
      const via = new Map([[start, null]]);
      const queue = [start];
      while (queue.length) {
        const node = queue.shift();
        for (const importer of importers.get(node) ?? []) {
          if (via.has(importer) || !(importer.startsWith("test/") || SCRIPT_TEST.test(importer)))
            continue;
          via.set(importer, node);
          queue.push(importer);
          if (tests.has(importer)) {
            graphReached = true;
            const chain = [importer];
            for (let next = via.get(importer); next; next = via.get(next)) chain.push(next);
            add(importer, `${chain.join(" → ")}`, "imports", chain.length);
          }
        }
      }
    }
    // A path is named by its suffixes of two or more segments, with or without the
    // extension: tests read fixtures relative to their own directory.
    const segments = path.split("/");
    const names = segments
      .slice(0, -1)
      .map((_, index) => segments.slice(index).join("/"))
      .flatMap((name) => [name, name.replace(/\.[^/.]+$/, "")]);
    // A test that walks a directory names it as a whole literal, not the file. Any
    // ancestor directory counts: a test that recurses `client/` reads `client/board/x.tsx`.
    const ancestors = segments
      .slice(0, -1)
      .map((_, index) => segments.slice(0, index + 1).join("/"));
    // A documentation change is checked by `effigy qa:docs`, and a changed test runs
    // itself; tests that merely walk `docs/` or `test/` would fill the cap without
    // testing the change. Milestone QA runs them.
    const directoryLiterals =
      DOCS.test(path) || isTestFile(path)
        ? []
        : ancestors.flatMap((dir) =>
            [`'${dir}'`, `"${dir}"`, `\`${dir}\``, `'${dir}/'`, `"${dir}/"`].map((literal) => [
              dir,
              literal,
            ]),
          );
    let named = false;
    for (const test of tests) {
      const text = scope.get(test);
      if (names.some((name) => text.includes(name))) {
        named = true;
        add(test, `names ${path}`, "names");
      } else {
        const hit = directoryLiterals.find(([, literal]) => text.includes(literal));
        if (hit) {
          named = true;
          add(test, `reads directory ${hit[0]}`, "reads directory");
        }
      }
    }
    // A production module a test loads by its literal path (a bundled entry, a dynamic
    // import) reaches the change through its production importers. The nearest such
    // module is the reason, so a hub's dependents are selected only where a test spells them.
    const bundledBy = new Set();
    for (const start of implementationsOf(path)) {
      const via = new Map([[start, null]]);
      const queue = [start];
      while (queue.length) {
        const node = queue.shift();
        for (const importer of importers.get(node) ?? []) {
          if (via.has(importer)) continue;
          via.set(importer, node);
          queue.push(importer);
          if (importer.startsWith("test/")) continue;
          const names = pathNames(importer);
          for (const test of tests) {
            if (bundledBy.has(test) || !names.some((name) => loaded.get(test).has(name))) continue;
            bundledBy.add(test);
            const chain = [importer];
            for (let next = via.get(importer); next; next = via.get(next)) chain.push(next);
            add(test, `bundles ${chain.join(" → ")}`, "bundles", chain.length);
            named = true;
            graphReached = true;
          }
        }
      }
    }
    if (!graphReached && !named && !isGraphNode(path) && !DOCS.test(path) && !isTestFile(path))
      unmapped.push(path);
  }

  // A board flow runs under nucleus-service, so npm test never selects it. Name it
  // when the change is the flow itself or a change that reaches the bundled board.
  const flows = new Map();
  const addFlow = (file, reason) => {
    if (!flows.has(file)) flows.set(file, []);
    flows.get(file).push(reason);
  };
  const mountedFlows = [...files].filter((path) => MOUNTED_FLOW.test(path)).sort();
  for (const path of changed) {
    if (MOUNTED_FLOW.test(path) && files.has(path)) addFlow(path, "changed flow");
    else if (BOARD_BUNDLE.test(path))
      for (const flow of mountedFlows) addFlow(flow, `board bundle ${path}`);
  }
  // Nearest first: tier, then a direct import before a chain through test helpers,
  // then the test the most changed files reach, then path. The cap keeps the nearest.
  const ranked = [...reasons.keys()].sort(
    (a, b) =>
      tier.get(a) - tier.get(b) ||
      (depth.get(a) ?? Infinity) - (depth.get(b) ?? Infinity) ||
      reasons.get(b).length - reasons.get(a).length ||
      (a < b ? -1 : a > b ? 1 : 0),
  );
  const selected = ranked.slice(0, max).sort();
  const deferred = ranked.slice(max).sort();
  return {
    tests: selected.map((file) => ({ file, reasons: reasons.get(file) })),
    deferred: deferred.map((file) => ({ file, reasons: reasons.get(file) })),
    unmapped: unmapped.sort(),
    flows: [...flows]
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([file, reasons]) => ({ file, reasons })),
  };
}

function git(args, options = {}) {
  const result = spawnSync("git", args, { encoding: "utf8", maxBuffer: 1 << 30, ...options });
  if (result.status !== 0)
    throw new Error(`git ${args.join(" ")} failed: ${(result.stderr || "").trim()}`);
  return result.stdout;
}

/** Read many blobs from one ref in a single `git cat-file --batch` process. */
export function readBlobs(ref, paths) {
  if (!paths.length) return new Map();
  const input = paths.map((path) => `${ref}:${path}\n`).join("");
  const { stdout } = spawnSync("git", ["cat-file", "--batch"], { input, maxBuffer: 1 << 30 });
  const result = new Map();
  let position = 0;
  for (const path of paths) {
    const end = stdout.indexOf(10, position);
    const header = stdout.toString("utf8", position, end).split(" ");
    position = end + 1;
    if (header.at(-1) === "missing") continue;
    const size = Number(header.at(-1));
    result.set(path, stdout.toString("utf8", position, position + size));
    position += size + 1;
  }
  return result;
}

/** Changed paths between the merge base of base and head, and the head tree the graph is read from. */
export function readRepository(base, head, paths = null) {
  const changed =
    paths ??
    git(["diff", "-z", "--no-renames", "--name-only", `${base}...${head}`])
      .split("\0")
      .filter(Boolean);
  const files = new Set(
    git(["ls-tree", "-r", "-z", "--name-only", head]).split("\0").filter(Boolean),
  );
  const testFiles = files.has(ACTIVE_TESTS_PATH)
    ? JSON.parse(readBlobs(head, [ACTIVE_TESTS_PATH]).get(ACTIVE_TESTS_PATH))
    : activeTests;
  const runnable = new Set([...testFiles, ...[...files].filter((path) => SCRIPT_TEST.test(path))]);
  const nodes = [...files].filter(
    (path) => isGraphNode(path) && (!isTestFile(path) || runnable.has(path)),
  );
  return { changed, files, sources: readBlobs(head, nodes), testFiles };
}

/**
 * Why `--run` cannot report committed-head results, or null. The selection is read
 * from `head`, but `npm test` runs the checkout's test files, so `head` must resolve
 * to the checkout's HEAD and no tracked file may differ from it, staged or unstaged,
 * or carry a flag (assume-unchanged, skip-worktree) that hides its edits from git
 * status. Untracked files are not read through the graph and do not count.
 */
export function committedRunProblem(head, { cwd = process.cwd() } = {}) {
  let selected;
  try {
    selected = git(["rev-parse", "--verify", "--quiet", `${head}^{commit}`], { cwd }).trim();
  } catch {
    return `${head} does not name a commit`;
  }
  const checkout = git(["rev-parse", "HEAD"], { cwd }).trim();
  if (selected !== checkout) {
    return `${head} is ${selected.slice(0, 10)}, but the checkout is at ${checkout.slice(0, 10)}; npm runs the checkout's test files, so check out ${head} first`;
  }
  // `git status` and `git diff` skip entries marked assume-unchanged (tag `h`) or
  // skip-worktree (tag `S`), so an edit to one reads as clean. Every normal entry is `H`.
  const hidden = git(["ls-files", "-v"], { cwd })
    .split("\n")
    .filter((line) => line && line[0] !== "H");
  if (hidden.length) {
    return `${hidden.length} tracked file(s) are marked assume-unchanged or skip-worktree, so git status cannot see their edits; clear the flag before the committed-head run`;
  }
  if (git(["status", "--porcelain", "--untracked-files=no"], { cwd }).trim()) {
    return "tracked files differ from HEAD; commit or discard them before the committed-head run";
  }
  return null;
}

/** Print a refusal and return the usage exit status. */
function reject(message) {
  console.error(message);
  return 2;
}

function main(argv) {
  // An unrecognised option is an error: a typo such as --rnu must not look like a clean, empty run.
  const positional = argv.filter((arg) => !arg.startsWith("-"));
  const unknown = argv.filter(
    (arg) =>
      arg.startsWith("-") &&
      arg !== "--run" &&
      !arg.startsWith("--head=") &&
      !arg.startsWith("--paths="),
  );
  if (unknown.length || positional.length > 1) {
    const extra = [...unknown, ...positional.slice(1)];
    return reject(
      `test:affected: unknown or extra argument ${extra.join(" ")}; usage: [base] [--run] [--head=<ref>] [--paths=<path,...>]`,
    );
  }
  const run = argv.includes("--run");
  const head = argv.find((arg) => arg.startsWith("--head="))?.slice("--head=".length) ?? "HEAD";
  const base = argv.find((arg) => !arg.startsWith("-")) ?? "origin/main";
  if (run) {
    const problem = committedRunProblem(head);
    if (problem) return reject(`test:affected: refusing --run: ${problem}`);
  }
  let mergeBase;
  try {
    mergeBase = git(["merge-base", base, head]).trim().slice(0, 10);
  } catch {
    return reject(`test:affected: no base ${base} (fetch it or pass a base)`);
  }
  // --paths replaces the diff: measuring a named change's selection and run time.
  const paths =
    argv
      .find((arg) => arg.startsWith("--paths="))
      ?.slice("--paths=".length)
      .split(",")
      .filter(Boolean) ?? null;
  const repository = readRepository(base, head, paths);
  const { changed } = repository;
  const { tests, deferred, unmapped, flows } = selectAffected(repository);
  const dirty = paths ? "" : git(["status", "--porcelain", "--untracked-files=no"]).trim();

  console.log(
    `test:affected: ${changed.length} changed path(s) against ${mergeBase} (head ${head})`,
  );
  if (dirty) console.log("test:affected: uncommitted changes are not selected; commit first");
  for (const { file, reasons } of [...tests, ...flows]) console.log(`  ${file}  ← ${reasons[0]}`);
  console.log(
    `test:affected: ${tests.length} test file(s) affected${flows.length ? `; ${flows.length} mounted board flow(s) run under nucleus-service, not npm test or --run (effigy engine:nextest -p nucleus-service)` : ""}`,
  );
  if (deferred.length)
    console.log(
      `test:affected: ${deferred.length} more file(s) are past the ${MAX_AFFECTED}-file cap and deferred to milestone QA; this is not a finding`,
    );
  if (unmapped.length)
    console.log(
      `test:affected: not in the import graph, so no test is selected for: ${unmapped.join(", ")}`,
    );
  if (!run || !tests.length) return 0;
  const result = spawnSync("npm", ["test", "--", ...tests.map((test) => test.file)], {
    stdio: "inherit",
  });
  return result.status ?? 1;
}

if (process.argv[1] && resolve(process.argv[1]) === import.meta.filename) {
  process.exitCode = main(process.argv.slice(2));
}
