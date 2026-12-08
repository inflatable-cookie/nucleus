import { execFileSync, spawnSync } from "node:child_process";

const commit = process.env.EFFIGY_RELEASE_COMMIT;
if (!/^[a-f0-9]{40}$/.test(commit ?? "")) throw Error("Missing release candidate commit");
const source = execFileSync("git", ["rev-parse", `${commit}^`], { encoding: "utf8" }).trim();
const query = `repos/{owner}/{repo}/actions/workflows/ci.yml/runs?event=workflow_dispatch&head_sha=${source}&per_page=100`;
const result = spawnSync("gh", ["api", "--paginate", "--slurp", query], { encoding: "utf8" });
if (result.status !== 0)
  throw Error(`Missing or inaccessible CI evidence for source ${source}: ${result.stderr.trim()}`);
const runs = JSON.parse(result.stdout)
  .flatMap((page) => page.workflow_runs)
  .filter((run) => run.head_sha === source && run.event === "workflow_dispatch");
if (runs.length !== 1)
  throw Error(`Expected exactly one CI run for source ${source}; found ${runs.length}`);
const [run] = runs;
if (run.status !== "completed" || run.conclusion !== "success")
  throw Error(`CI ${run.html_url} is ${run.status}/${run.conclusion}`);
console.log(`CI passed for source ${source}: ${run.html_url}`);
