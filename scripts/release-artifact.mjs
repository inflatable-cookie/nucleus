import { mkdir, readdir, rm } from "node:fs/promises";
import { resolve } from "node:path";
import { packageEngineRelease } from "./package-engine-release.mjs";

const out = resolve(".effigy/release-artifacts");
await rm(out, { recursive: true, force: true });
await mkdir(out, { recursive: true });
await packageEngineRelease(out);
const files = await readdir(out);
if (
  files.length !== 2 ||
  !files.some((f) => f.endsWith(".tar.gz")) ||
  !files.some((f) => f.endsWith(".tar.gz.sha256"))
)
  throw Error("Packager did not produce exactly the archive and sidecar");
