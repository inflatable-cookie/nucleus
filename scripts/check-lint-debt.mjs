import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";

// Run the unsuppressed configuration to stop deferred findings from growing.
const result = spawnSync(process.execPath, ["node_modules/oxlint/bin/oxlint", "-c", "oxlint.config.mts", "--type-aware", "-f", "json"], {
  encoding: "utf8",
  env: { ...process.env, NUCLEUS_LINT_DEBT: "1" },
  maxBuffer: 16 * 1024 * 1024,
});
if (result.error || !result.stdout) {
  process.stderr.write(result.stderr || String(result.error || "oxlint returned no diagnostics"));
  process.exit(1);
}
let output;
try { output = JSON.parse(result.stdout); }
catch { process.stderr.write(result.stderr || result.stdout); process.exit(1); }
if (!Array.isArray(output.diagnostics) || result.status === null || result.status > 1) {
  process.stderr.write(result.stderr || "oxlint did not produce a valid result\n");
  process.exit(1);
}
const counts = {};
for (const diagnostic of output.diagnostics) {
  const key = `${diagnostic.filename}:${diagnostic.code ?? diagnostic.message}`;
  counts[key] = (counts[key] ?? 0) + 1;
}
const baseline = JSON.parse(readFileSync("scripts/lint-debt.json", "utf8"));
const added = Object.entries(counts).filter(([key, count]) => count > (baseline[key] ?? 0));
for (const [key, count] of added) process.stderr.write(`${key}: ${baseline[key] ?? 0} -> ${count}\n`);
if (added.length) process.exit(1);
process.stdout.write(`Lint debt ratchet: ${output.diagnostics.length} existing findings; none increased.\n`);
