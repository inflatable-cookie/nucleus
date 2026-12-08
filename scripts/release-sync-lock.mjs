import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";

const paths = ["engine/Cargo.lock", "package-lock.json"];
const git = (root, ...args) => execFileSync("git", args, { cwd: root, encoding: "utf8" }).trim();
const journalPath = (root) => join(root, ".effigy", "nucleus-release-locks.json");

// Refuse to overwrite edits made after an interrupted run. The journal is
// written before either file changes and remains available after a hard kill.
export function recoverLocks(root) {
  let journal;
  try {
    journal = JSON.parse(readFileSync(journalPath(root), "utf8"));
  } catch (error) {
    if (error.code === "ENOENT") return;
    throw error;
  }
  const head = git(root, "rev-parse", "HEAD");
  if (head !== journal.head) {
    // Effigy committed the candidate; the locks are part of that commit.
    for (const path of paths) {
      if (
        git(root, "show", `HEAD:${path}`) !==
        Buffer.from(journal.after[path], "base64").toString().trimEnd()
      ) {
        throw Error(`Release lock recovery refused: ${path} differs from the prepared commit`);
      }
    }
    rmSync(journalPath(root));
    return "committed";
  }
  for (const path of paths) {
    const actual = readFileSync(join(root, path));
    if (
      ![journal.before[path], journal.after[path]].some((value) =>
        actual.equals(Buffer.from(value, "base64")),
      )
    ) {
      throw Error(`Release lock recovery refused: ${path} has unexpected edits`);
    }
    const staged = execFileSync("git", ["show", `:${path}`], { cwd: root });
    if (
      ![journal.before[path], journal.after[path]].some((value) =>
        staged.equals(Buffer.from(value, "base64")),
      )
    ) {
      throw Error(`Release lock recovery refused: ${path} has unexpected staged edits`);
    }
  }
  execFileSync("git", ["restore", "--source=HEAD", "--staged", "--worktree", "--", ...paths], {
    cwd: root,
  });
  rmSync(journalPath(root));
  return "restored";
}

export function prepareLocks(root, version, members, checkpoint = () => {}) {
  if (!/^\d+\.\d+\.\d+$/.test(version)) throw Error("Invalid selected release version");
  if (git(root, "status", "--porcelain", "--untracked-files=all"))
    throw Error("Release lock preparation needs a clean worktree");
  const before = Object.fromEntries(paths.map((path) => [path, readFileSync(join(root, path))]));
  const npm = JSON.parse(before["package-lock.json"]);
  if (npm.name !== "nucleus" || !npm.packages?.[""]) throw Error("Unexpected npm lockfile");
  npm.version = version;
  npm.packages[""].version = version;
  const remaining = new Map(members.map((member) => [member.name, member.version]));
  if (!remaining.size || remaining.size !== members.length)
    throw Error("Invalid Cargo workspace members");
  const cargo = before["engine/Cargo.lock"]
    .toString()
    .replaceAll(/\[\[package\]\]\n[\s\S]*?(?=\n\[\[package\]\]|$)/g, (block) => {
      const name = block.match(/^name = "([^"]+)"$/m)?.[1];
      if (!remaining.has(name) || /^source = /m.test(block)) return block;
      const current = block.match(/^version = "([^"]+)"$/m)?.[1];
      if (current !== remaining.get(name)) throw Error(`Unexpected Cargo lock version for ${name}`);
      remaining.delete(name);
      return block.replace(/^version = "[^"]+"$/m, `version = "${version}"`);
    });
  if (remaining.size)
    throw Error(`Cargo lock lacks workspace members: ${[...remaining.keys()].join(", ")}`);
  const after = {
    "engine/Cargo.lock": Buffer.from(cargo),
    "package-lock.json": Buffer.from(`${JSON.stringify(npm, null, 2)}\n`),
  };
  const encode = (files) =>
    Object.fromEntries(paths.map((path) => [path, files[path].toString("base64")]));
  const journal = {
    head: git(root, "rev-parse", "HEAD"),
    before: encode(before),
    after: encode(after),
  };
  mkdirSync(dirname(journalPath(root)), { recursive: true });
  const journalTemp = `${journalPath(root)}.${randomUUID()}.tmp`;
  writeFileSync(journalTemp, JSON.stringify(journal), { flag: "wx", mode: 0o600 });
  renameSync(journalTemp, journalPath(root));
  try {
    for (const path of paths) {
      const temporary = join(root, ".effigy", `nucleus-release-${path.replaceAll("/", "-")}.tmp`);
      writeFileSync(temporary, after[path], { mode: statSync(join(root, path)).mode & 0o777 });
      renameSync(temporary, join(root, path));
      checkpoint(path);
    }
    execFileSync("git", ["add", "--", ...paths], { cwd: root });
    checkpoint("staged");
  } catch (error) {
    recoverLocks(root);
    throw error;
  }
}

if (process.argv[1] && resolve(process.argv[1]) === import.meta.filename) {
  if (process.env.NUCLEUS_RELEASE_WRAPPER !== "1")
    throw Error("Run releases with effigy release:run so lockfile failures can be recovered");
  const root = process.cwd();
  const plan = JSON.parse(
    execFileSync("effigy", ["--json", "release", "--plan"], { encoding: "utf8" }),
  );
  const version = plan.result.identities.find(
    (identity) => identity.name === "nucleus",
  )?.next_version;
  const metadata = JSON.parse(
    execFileSync(
      "cargo",
      [
        "metadata",
        "--locked",
        "--manifest-path",
        "engine/Cargo.toml",
        "--no-deps",
        "--format-version",
        "1",
      ],
      { encoding: "utf8" },
    ),
  );
  const members = metadata.packages.filter((pkg) => metadata.workspace_members.includes(pkg.id));
  prepareLocks(root, version, members);
}
