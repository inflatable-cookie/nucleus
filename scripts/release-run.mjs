import { spawn } from "node:child_process";
import { existsSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { recoverLocks } from "./release-sync-lock.mjs";

const args = process.argv.slice(2);
if (!["run", "resume", "abort"].includes(args[0]))
  throw Error("Usage: effigy release:run -- run [--to certify] | resume <run> | abort --yes");
const root = process.cwd();
const marker = join(root, ".effigy", "nucleus-release-recovered");
function recover() {
  if (recoverLocks(root) === "restored") {
    mkdirSync(join(root, ".effigy"), { recursive: true });
    writeFileSync(marker, "Abort the unpublished Effigy run before starting another.\n");
  }
}
recover();
if (existsSync(marker) && args[0] !== "abort")
  throw Error(
    "Lockfiles were recovered; run effigy release:run -- abort --yes before starting a new release",
  );
const child = spawn("effigy", ["release", ...args], {
  stdio: "inherit",
  env: { ...process.env, NUCLEUS_RELEASE_WRAPPER: "1" },
});
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => child.kill(signal));
const result = await new Promise((resolve, reject) => {
  child.on("error", reject);
  child.on("exit", (code, signal) => resolve({ code, signal }));
}).finally(recover);
if (args[0] === "abort" && result.code === 0) rmSync(marker, { force: true });
process.exitCode = result.signal === "SIGINT" ? 130 : result.signal ? 143 : (result.code ?? 1);
