import { mkdtemp, rm } from "node:fs/promises";
import { isAbsolute, join } from "node:path";
import { configuredScratchRoot } from "../shared/scratch-root.mjs";
import { withReleaseDestination } from "./install-engine-release.mjs";
import { packageEngineRelease } from "./package-engine-release.mjs";

const args = process.argv.slice(2);
if (args.length !== 1 || !isAbsolute(args[0])) {
  throw Error("Usage: effigy engine:stage -- /absolute/builds-root");
}
const release = await withReleaseDestination(args[0], async (install) => {
  const output = await mkdtemp(join(configuredScratchRoot(), "engine-stage-"));
  try {
    const archive = await packageEngineRelease(output);
    return await install(archive);
  } finally {
    await rm(output, { recursive: true, force: true });
  }
});
console.log(release);
