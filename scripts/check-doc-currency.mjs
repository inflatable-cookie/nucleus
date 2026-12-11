#!/usr/bin/env node
// Check that current Markdown names no retired CLI command and no missing source path.
// Retired specs, `retired/` folders and changelog history are out of scope. A line that
// labels its own history ("removed", "retired", ...) may name a retired form or a path
// that no longer exists. Other missing paths are recorded in the baseline, which may only
// shrink: a new one fails, and a baseline entry that no longer applies fails until removed.
// `node scripts/check-doc-currency.mjs --write-baseline` regenerates the baseline.
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";

const root = process.cwd();
const BASELINE = "scripts/doc-currency-baseline.json";

// The one list of retired names. Each names a command form a current doc must not show.
const RETIRED = [
  {
    name: "nucleus complete",
    pattern: /\bnucleus\s+complete\b/,
    note: "removed top-level command",
  },
  { name: "set_lane", pattern: /\bset_lane\b/, note: "removed control action" },
  { name: "lead.set-tags", pattern: /\blead\.set-tags\b/, note: "removed verb" },
];
const HISTORY =
  /\b(?:removed|retired|deleted|historical|historically|formerly|superseded|no longer)\b/i;
const SOURCE_PATH =
  /^(?:\.\/)?[\w.-]+(?:\/[\w.-]+)+\.(?:ts|tsx|mjs|cjs|js|rs|py|svelte|toml|json|md)$/;
const byText = (a, b) => (a < b ? -1 : a > b ? 1 : 0);

const files = execFileSync(
  "git",
  ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "*.md"],
  { encoding: "utf8" },
)
  .split("\0")
  .filter(Boolean)
  .filter(
    (file) =>
      !file.split("/").includes("retired") &&
      !file.startsWith("CHANGELOG") &&
      !file.startsWith("changelog.d/"),
  );

function readBaseline() {
  let recorded;
  try {
    recorded = JSON.parse(readFileSync(path.resolve(root, BASELINE), "utf8"));
  } catch (error) {
    if (error.code === "ENOENT") return new Map();
    throw error;
  }
  return new Map(Object.entries(recorded).map(([file, tokens]) => [file, new Set(tokens)]));
}

let errors = 0;
const report = (where, message) => {
  process.stderr.write(`${where}: ${message}\n`);
  errors++;
};

const retired = [];
const missing = new Map(); // file -> Map(token -> line)
for (const file of files) {
  let inFence = false;
  const lines = readFileSync(file, "utf8").split("\n");
  lines.forEach((text, index) => {
    if (/^\s*(?:```|~~~)/.test(text)) {
      inFence = !inFence;
      return;
    }
    if (HISTORY.test(text)) return;
    for (const term of RETIRED) {
      if (term.pattern.test(text)) {
        retired.push({
          where: `${file}:${index + 1}`,
          message: `retired name \`${term.name}\` (${term.note})`,
        });
      }
    }
    const spans = inFence ? [text] : [...text.matchAll(/`([^`\n]+)`/g)].map((match) => match[1]);
    for (const token of spans.flatMap((span) => span.split(/\s+/))) {
      const candidate = token.replace(/#.*$/, "").replace(/:\d+(?:-\d+)?$/, "");
      if (!SOURCE_PATH.test(candidate)) continue;
      if (existsSync(path.resolve(root, candidate.replace(/^\.\//, "")))) continue;
      if (!missing.has(file)) missing.set(file, new Map());
      if (!missing.get(file).has(candidate)) missing.get(file).set(candidate, index + 1);
    }
  });
}

if (process.argv.includes("--write-baseline")) {
  const recorded = {};
  for (const file of [...missing.keys()].sort(byText)) {
    recorded[file] = [...missing.get(file).keys()].sort(byText);
  }
  mkdirSync(path.dirname(path.resolve(root, BASELINE)), { recursive: true });
  writeFileSync(path.resolve(root, BASELINE), `${JSON.stringify(recorded, null, 2)}\n`);
  process.stdout.write(`Wrote ${BASELINE}\n`);
  process.exit(0);
}

for (const { where, message } of retired) report(where, message);

const baseline = readBaseline();
for (const [file, tokens] of missing) {
  for (const [token, line] of tokens) {
    if (baseline.get(file)?.has(token)) continue;
    report(
      `${file}:${line}`,
      `missing source path \`${token}\`; fix it, label the line as history, or regenerate the baseline`,
    );
  }
}
for (const [file, tokens] of baseline) {
  for (const token of tokens) {
    if (missing.get(file)?.has(token)) continue;
    report(BASELINE, `stale entry for ${file}: \`${token}\` no longer applies; remove it`);
  }
}

if (errors) process.exitCode = 1;
else process.stdout.write("Documentation currency check passed\n");
