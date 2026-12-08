import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import { configuredScratchRoot } from "../shared/scratch-root.mjs";

function main() {
  const input = JSON.parse(readFileSync(process.env.EFFIGY_RELEASE_INPUT, "utf8"));
  if (input.schema !== "effigy.release.input.v1" || input.identities?.length !== 1)
    throw Error("Invalid release input");
  const tag = input.identities[0].tag;
  if (!/^v\d+\.\d+\.\d+$/.test(tag)) throw Error("Invalid release tag");
  const files = input.artifacts.find((a) => a.name === "engine")?.files;
  if (files?.length !== 2 || files.some((f) => !/^[a-f0-9]{64}$/.test(f.sha256)))
    throw Error("Expected the two certified files");
  for (const file of files) {
    const digest = createHash("sha256").update(readFileSync(file.path)).digest("hex");
    if (digest !== file.sha256) throw Error("Certified artifact digest changed");
  }
  const names = files.map((f) => basename(f.path));
  if (
    new Set(names).size !== 2 ||
    !names.includes(`nucleus-${tag}-aarch64-apple-darwin.tar.gz`) ||
    !names.includes(`nucleus-${tag}-aarch64-apple-darwin.tar.gz.sha256`)
  )
    throw Error("Unexpected certified asset names");
  const candidate = input.candidate_commit;
  if (!/^[a-f0-9]{40}$/.test(candidate ?? "")) throw Error("Missing certified commit");
  const refs = execFileSync(
    "git",
    ["ls-remote", "origin", `refs/tags/${tag}`, `refs/tags/${tag}^{}`],
    { encoding: "utf8" },
  )
    .trim()
    .split("\n")
    .filter(Boolean)
    .map((line) => line.split("\t"));
  const remoteTag =
    refs.find(([, ref]) => ref.endsWith("^{}"))?.[0] ??
    refs.find(([, ref]) => ref === `refs/tags/${tag}`)?.[0];
  if (remoteTag !== candidate) throw Error("Remote tag is missing or points to a different commit");
  const repo = execFileSync(
    "gh",
    ["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
    { encoding: "utf8" },
  ).trim();
  const result = spawnSync("gh", ["api", "-i", `repos/${repo}/releases/tags/${tag}`], {
    encoding: "utf8",
  });
  const status = Number(result.stdout.match(/^HTTP\/\S+\s+(\d+)/)?.[1]);
  function output(committed, note) {
    writeFileSync(
      process.env.EFFIGY_RELEASE_OUTPUT,
      JSON.stringify({ schema: "effigy.release.output.v1", committed, note }),
    );
  }
  if (status === 404) {
    if (process.argv[2] === "check") {
      output(false, "Release is absent");
      return;
    }
    if (process.argv[2] !== "publish") throw Error("Release is absent");
    // Failure after this point is unknown; never clobber existing assets.
    execFileSync(
      "gh",
      [
        "release",
        "create",
        tag,
        "--verify-tag",
        "--title",
        tag,
        "--generate-notes",
        ...files.map((f) => f.path),
      ],
      { stdio: "inherit" },
    );
    output(true, `Published ${tag}`);
    return;
  }
  if (status !== 200)
    throw Error(`Cannot inspect GitHub release: ${result.stderr || result.stdout}`);
  const boundary = result.stdout.match(/\r?\n\r?\n/);
  if (!boundary) throw Error("GitHub release response has no body");
  const release = JSON.parse(result.stdout.slice(boundary.index + boundary[0].length));
  const assets = release.assets ?? [];
  if (
    release.draft ||
    assets.length !== 2 ||
    names.some((name) => !assets.some((asset) => asset.name === name && asset.state === "uploaded"))
  ) {
    output("unknown", "Release assets are incomplete or conflicting");
    if (process.argv[2] !== "check") throw Error("Release assets are incomplete or conflicting");
    return;
  }
  const scratch = mkdtempSync(join(configuredScratchRoot(), "release-verify-"));
  try {
    execFileSync("gh", ["release", "download", tag, "--repo", repo, "--dir", scratch], {
      stdio: "inherit",
    });
    for (const f of files)
      if (
        createHash("sha256")
          .update(readFileSync(join(scratch, basename(f.path))))
          .digest("hex") !== f.sha256
      ) {
        output("unknown", "Published asset digest conflicts with the candidate");
        if (process.argv[2] !== "check")
          throw Error("Published asset digest conflicts with the candidate");
        return;
      }
    if (process.argv[2] === "publish") throw Error("Release already exists; refusing to overwrite");
    if (process.argv[2] === "verify") {
      const builds = join(scratch, "builds");
      execFileSync("mkdir", [builds]);
      const archive = join(
        scratch,
        names.find((n) => n.endsWith(".tar.gz")),
      );
      const installed = execFileSync(
        "node",
        ["scripts/install-engine-release.mjs", archive, builds],
        { encoding: "utf8" },
      ).trim();
      execFileSync(join(installed, "nucleus"), ["--help"], { stdio: "inherit" });
    }
    output(true, `Verified ${release.html_url}`);
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
}

main();
