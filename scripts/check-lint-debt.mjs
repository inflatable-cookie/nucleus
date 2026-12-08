import { spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { compareDebt, countDiagnostics } from "./lint-debt.mjs";

const update = process.argv[2] === "--update";
if (process.argv.length > (update ? 3 : 2)) {
  process.stderr.write("Usage: node scripts/check-lint-debt.mjs [--update]\n");
  process.exit(2);
}

// Run the unsuppressed configuration to stop deferred findings from growing.
const result = spawnSync(
  process.execPath,
  ["node_modules/oxlint/bin/oxlint", "-c", "oxlint.config.mts", "--type-aware", "-f", "json"],
  {
    encoding: "utf8",
    env: { ...process.env, NUCLEUS_LINT_DEBT: "1" },
    maxBuffer: 16 * 1024 * 1024,
  },
);
if (result.error || !result.stdout) {
  process.stderr.write(result.stderr || String(result.error || "oxlint returned no diagnostics"));
  process.exit(1);
}
let output;
try {
  output = JSON.parse(result.stdout);
} catch {
  process.stderr.write(result.stderr || result.stdout);
  process.exit(1);
}
if (!Array.isArray(output.diagnostics) || result.status === null || result.status > 1) {
  process.stderr.write(result.stderr || "oxlint did not produce a valid result\n");
  process.exit(1);
}
const counts = countDiagnostics(output.diagnostics);
const baseline = JSON.parse(readFileSync("scripts/lint-debt.json", "utf8"));
const { increased, reduced } = compareDebt(baseline, counts);
for (const { key, before, after } of increased)
  process.stderr.write(`${key}: ${before} -> ${after}\n`);
if (increased.length) process.exit(1);
if (update) {
  writeFileSync("scripts/lint-debt.json", `${JSON.stringify(counts, null, 2)}\n`);
  process.stdout.write(`Updated lint debt: ${output.diagnostics.length} findings.\n`);
} else if (reduced.length) {
  process.stderr.write("Lint debt decreased; run node scripts/check-lint-debt.mjs --update.\n");
  process.exit(1);
} else {
  process.stdout.write(
    `Lint debt ratchet: ${output.diagnostics.length} existing findings; none increased.\n`,
  );
}
