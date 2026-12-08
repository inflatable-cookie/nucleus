import { execFileSync, spawnSync } from "node:child_process";
import { statSync } from "node:fs";
import { chmod, copyFile, mkdir, mkdtemp, rm } from "node:fs/promises";
import { isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { configuredScratchRoot } from "../shared/scratch-root.mjs";
import { buildEngineBoard } from "./build-web.mjs";

const root = fileURLToPath(new URL("..", import.meta.url));
const archiveTool = fileURLToPath(new URL("engine-release-archive.py", import.meta.url));
const platform = "aarch64-apple-darwin";

function cleanRevision(source) {
  const git = (...args) => execFileSync("git", args, { cwd: source, encoding: "utf8" }).trim();
  const revision = git("rev-parse", "HEAD");
  if (git("status", "--porcelain", "--untracked-files=all")) {
    throw Error("Package the engine from a clean checkout of the intended release revision.");
  }
  if (
    git("ls-files", "-v", "-z")
      .split("\0")
      .some((entry) => entry && !entry.startsWith("H "))
  ) {
    throw Error("Package the engine from a checkout with all tracked inputs visible to Git.");
  }
  return revision;
}

function signingFingerprint() {
  const identities = execFileSync("security", ["find-identity", "-v", "-p", "codesigning"], {
    encoding: "utf8",
  });
  const fingerprints = new Set(
    Array.from(
      identities.matchAll(/^\s*\d+\)\s+([0-9A-F]{40})\s+"Apple Development:/gm),
      (match) => match[1],
    ),
  );
  const configured = process.env.NUCLEUS_CODESIGN_IDENTITY?.trim().toUpperCase();
  if (configured === undefined && fingerprints.size === 1) return [...fingerprints][0];
  if (fingerprints.has(configured)) return configured;
  throw Error(
    "Set NUCLEUS_CODESIGN_IDENTITY to the 40-digit fingerprint of an available Apple Development identity.",
  );
}

function buildEngine(source, env) {
  const manifest = ["--manifest-path", "engine/Cargo.toml"];
  const options = {
    cwd: source,
    env,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "inherit"],
    maxBuffer: 32 * 1024 * 1024,
  };
  const metadata = JSON.parse(
    execFileSync(
      "oxide",
      [
        "exec",
        ...manifest,
        "--",
        "cargo",
        "metadata",
        ...manifest,
        "--locked",
        "--no-deps",
        "--format-version",
        "1",
      ],
      options,
    ),
  );
  const version = metadata.packages.find((pkg) => pkg.name === "nucleus-cli")?.version;
  if (!version) throw Error("Cargo metadata reported no nucleus-cli version.");
  const build = spawnSync(
    "oxide",
    [
      "build",
      "--profile",
      "release",
      "--locked",
      ...manifest,
      "--target",
      platform,
      "-p",
      "nucleus-cli",
      "--bin",
      "nucleus",
      "--message-format=json-render-diagnostics",
    ],
    options,
  );
  if (build.error) throw build.error;
  if (build.status !== 0) throw Error(`Oxide build failed (${build.signal ?? build.status}).`);
  // Cargo reports the executable even when it reuses a fresh artifact.
  const artifacts = build.stdout
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
  const executable = artifacts.find(
    (artifact) =>
      artifact.reason === "compiler-artifact" &&
      artifact.target.name === "nucleus" &&
      artifact.executable,
  )?.executable;
  if (!executable) throw Error("The Oxide build reported no nucleus executable.");
  return { executable, version };
}

export async function packageEngineRelease(out, source = root) {
  if (process.platform !== "darwin" || process.arch !== "arm64") {
    throw Error(`Packaging requires a native ${platform} host.`);
  }
  if (!statSync(out, { throwIfNoEntry: false })?.isDirectory()) {
    throw Error(`Expected an existing package output directory at ${out}.`);
  }
  const revision = cleanRevision(source);
  const fingerprint = signingFingerprint();
  const workspace = await mkdtemp(join(configuredScratchRoot(), "engine-package-"));
  try {
    const env = { ...process.env, TMPDIR: workspace, TMP: workspace, TEMP: workspace };
    const { executable, version } = buildEngine(source, env);
    const binary = join(workspace, "nucleus");
    await copyFile(executable, binary);
    await chmod(binary, 0o700);
    execFileSync(
      "codesign",
      [
        "--force",
        "--sign",
        fingerprint,
        "--identifier",
        "com.inflatable-cookie.nucleus",
        "--timestamp=none",
        binary,
      ],
      { env, stdio: "inherit" },
    );
    execFileSync("codesign", ["--verify", "--strict", binary], { env, stdio: "inherit" });
    await buildEngineBoard(join(workspace, "board-assets"), source);
    const skill = join("skills", "nucleus");
    await mkdir(join(workspace, skill), { recursive: true, mode: 0o700 });
    for (const name of ["SKILL.md", "batch.md", "operator-admin.md"]) {
      await copyFile(join(source, skill, name), join(workspace, skill, name));
    }
    if (cleanRevision(source) !== revision)
      throw Error("The checkout revision changed during packaging.");
    return execFileSync("python3", [archiveTool, "pack", workspace, out, version, revision], {
      env,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "inherit"],
    }).trim();
  } finally {
    await rm(workspace, { recursive: true, force: true });
  }
}

if (process.argv[1] && resolve(process.argv[1]) === import.meta.filename) {
  const args = process.argv.slice(2);
  const [out, flag, source] = args;
  if (
    !out ||
    !isAbsolute(out) ||
    (args.length !== 1 && (args.length !== 3 || flag !== "--source" || !isAbsolute(source)))
  ) {
    throw Error(
      "Usage: effigy engine:package -- /absolute/output-directory [--source /absolute/clean-checkout]",
    );
  }
  console.log(await packageEngineRelease(out, source));
}
