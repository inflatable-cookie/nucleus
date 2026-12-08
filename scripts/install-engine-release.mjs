import { execFileSync } from "node:child_process";
import { lstatSync, renameSync, statSync } from "node:fs";
import { mkdir, mkdtemp, rm } from "node:fs/promises";
import { isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const archiveTool = fileURLToPath(new URL("engine-release-archive.py", import.meta.url));
const fileIdentity = { bigint: true, throwIfNoEntry: false };

function sameDirectory(expected, actual) {
  return actual?.isDirectory() && expected.dev === actual.dev && expected.ino === actual.ino;
}

// Pin the builds and releases directories before a stage starts building.
export async function withReleaseDestination(buildsRoot, stage) {
  const buildsDirectory = statSync(buildsRoot, fileIdentity);
  if (!buildsDirectory?.isDirectory()) {
    throw Error(`Expected an existing engine builds root at ${buildsRoot}.`);
  }
  const changed = () => Error(`The engine builds destination changed: ${buildsRoot}.`);
  const cwd = process.cwd();
  try {
    // Relative writes stay in the directory we entered, even if its name is replaced.
    process.chdir(buildsRoot);
    if (!sameDirectory(buildsDirectory, statSync(".", fileIdentity))) throw changed();
    try {
      await mkdir("releases", { mode: 0o700 });
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
    }
    const releases = join(buildsRoot, "releases");
    const releasesDirectory = lstatSync("releases", fileIdentity);
    if (!releasesDirectory?.isDirectory()) {
      throw Error(`Expected a real engine releases directory at ${releases}.`);
    }
    process.chdir("releases");
    if (!sameDirectory(releasesDirectory, statSync(".", fileIdentity))) throw changed();
    function checkDestination() {
      if (
        !sameDirectory(buildsDirectory, statSync(buildsRoot, fileIdentity)) ||
        !sameDirectory(releasesDirectory, lstatSync(releases, fileIdentity))
      )
        throw changed();
    }
    checkDestination();
    return await stage(async (archive) => {
      checkDestination();
      const staging = await mkdtemp(".stage-");
      try {
        const revision = execFileSync("python3", [archiveTool, "unpack", archive, staging], {
          encoding: "utf8",
          stdio: ["ignore", "pipe", "inherit"],
        }).trim();
        const release = join(releases, revision);
        checkDestination();
        if (lstatSync(revision, fileIdentity))
          throw Error(`Engine release already exists at ${release}.`);
        // An install publishes a nonempty directory, so a concurrent install can only win once.
        renameSync(staging, revision);
        try {
          checkDestination();
        } catch (error) {
          renameSync(revision, staging);
          throw error;
        }
        return release;
      } finally {
        await rm(staging, { recursive: true, force: true });
      }
    });
  } finally {
    process.chdir(cwd);
  }
}

if (process.argv[1] && resolve(process.argv[1]) === import.meta.filename) {
  const args = process.argv.slice(2);
  if (args.length !== 2 || !args.every(isAbsolute)) {
    throw Error("Usage: effigy engine:install -- /absolute/archive.tar.gz /absolute/builds-root");
  }
  const [archive, buildsRoot] = args;
  console.log(await withReleaseDestination(buildsRoot, (install) => install(archive)));
}
