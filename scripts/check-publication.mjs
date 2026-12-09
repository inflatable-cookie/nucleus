import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";

// Exact synthetic fixture files may retain deliberate artifact samples. This
// never exempts their content or names from the private-name and path rules.
export const syntheticArtifactFixtures = new Set([
  "test/fixtures/publication/synthetic.log",
  "test/fixtures/publication/synthetic-diff.html",
  "test/fixtures/publication/synthetic.png",
]);
// These exact tests exercise mounted-volume behavior using synthetic labels.
// An exception permits only that volume prefix, never a whole file or private name.
export const syntheticVolumeFixtures = {
  "test/settings-pool.test.ts": ["retired-volume"],
  "test/backups-panel-ui.test.ts": ["example-volume"],
};
// Documented false positives where an ordinary phrase contains a denylisted word.
// An exception masks only those exact phrases in that file before private-name
// matching; any other occurrence in the file still fails.
export const documentedFalsePositives = {
  "docs/knowledge/quality/code/retired/N5.csv": [["mon", "key-patched"].join("")],
};
const imageExtension = /\.(?:png|jpe?g|gif|webp|avif|ico|bmp|tiff?|svg)$/i;
const assetFolder = /^(?:(?:docs|engine)\/)?assets\//;
const machinePath =
  /(?<![\w./\\-])(?:file:\/\/(?:localhost)?\/?)?(?:\/(?:Users|Volumes|home|root|var\/root)\/[^\s\u0000"'`<>;,)}\]]+|[a-z]:[\\/]+(?:Users|Documents and Settings)[\\/]+[^\s"'<>]+)/gi;

class PublicationConfigError extends Error {}

function escapeRegExp(value) {
  return value.replaceAll(/[.*+?^${}()|[\]\\]/g, String.raw`\$&`);
}

// Decode one JSON string layer only in data files. Source escapes can describe
// regex syntax rather than a literal path and must retain their original meaning.
function searchableBody(file, text) {
  const parts = [text];
  if (/\.json$/i.test(file)) {
    const strings = /"(?:[^"\\\u0000-\u001f]|\\(?:["\\/bfnrt]|u[\da-fA-F]{4}))*"/g;
    for (const match of text.matchAll(strings)) parts.push(JSON.parse(match[0]));
  }
  return parts.join("\n");
}

function maskFalsePositives(file, body) {
  const phrases = documentedFalsePositives[file] ?? [];
  let masked = body;
  for (const phrase of phrases)
    masked = masked.replaceAll(new RegExp(escapeRegExp(phrase), "gi"), " ");
  return masked;
}

function localSetting(source, key) {
  const match = source.match(new RegExp(`^\\s*(?:export\\s+)?${key}\\s*=\\s*(.*?)\\s*$`, "m"));
  if (!match) return undefined;
  const raw = match[1];
  if ((raw.startsWith('"') && raw.endsWith('"')) || (raw.startsWith("'") && raw.endsWith("'")))
    return raw.slice(1, -1);
  return raw.replace(/\s+#.*$/, "").trim();
}

function configuredDenylist(root, env) {
  const local = resolve(root, ".agents.local.env");
  const setting =
    env.NUCLEUS_PUBLICATION_DENYLIST ??
    (existsSync(local)
      ? localSetting(readFileSync(local, "utf8"), "NUCLEUS_PUBLICATION_DENYLIST")
      : undefined);
  const configured = setting?.trim();
  return configured ? resolve(root, configured) : undefined;
}

function primaryWorktreeRoot(root) {
  try {
    const [gitDir, commonDir] = execFileSync(
      "git",
      ["rev-parse", "--git-dir", "--git-common-dir"],
      { cwd: root, encoding: "utf8" },
    )
      .trim()
      .split(/\r?\n/);
    if (!gitDir || !commonDir || resolve(root, gitDir) === resolve(root, commonDir))
      return undefined;
    const list = execFileSync("git", ["worktree", "list", "--porcelain"], {
      cwd: root,
      encoding: "utf8",
    });
    const first = list.match(/^worktree (.+)$/m)?.[1];
    return first ? resolve(first) : undefined;
  } catch {
    return undefined;
  }
}

function resolveDenylistPath(root, env) {
  const configured = configuredDenylist(root, env);
  if (configured) return { path: configured, required: true };
  const local = resolve(root, ".publication-denylist");
  if (existsSync(local)) return { path: local, required: false };
  // Linked worktrees inherit the primary checkout's local denylist when they
  // do not override it, so task and QA worktrees run the same gate as main.
  const primary = primaryWorktreeRoot(root);
  if (!primary) return undefined;
  const primaryEnv =
    env.NUCLEUS_PUBLICATION_DENYLIST === undefined
      ? {}
      : { NUCLEUS_PUBLICATION_DENYLIST: env.NUCLEUS_PUBLICATION_DENYLIST };
  const primaryConfigured = configuredDenylist(primary, primaryEnv);
  if (primaryConfigured) return { path: primaryConfigured, required: true };
  const primaryLocal = resolve(primary, ".publication-denylist");
  return existsSync(primaryLocal) ? { path: primaryLocal, required: false } : undefined;
}

export function publicationDenylist(root, env = process.env) {
  const resolved = resolveDenylistPath(root, env);
  if (!resolved) return [];
  if (!existsSync(resolved.path)) {
    if (resolved.required)
      throw new PublicationConfigError("Configured publication denylist is missing");
    return [];
  }
  const source = readFileSync(resolved.path, "utf8");
  if (/[\u0000-\u0008\x0b\u000c\x0e-\u001f\ufffd]/.test(source))
    throw new PublicationConfigError(
      "Publication denylist must be UTF-8 text with one name per line",
    );
  return source
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith("#"));
}

export function checkPublication(root, { env = process.env } = {}) {
  const names = publicationDenylist(root, env).map((name) => name.toLowerCase());
  const entries = execFileSync("git", ["ls-files", "-z", "--stage"], {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  })
    .split("\0")
    .filter(Boolean)
    .map((entry) => {
      const match = /^(\d+) ([0-9a-f]+) (\d)\t([\s\S]*)$/.exec(entry);
      if (!match || match[3] !== "0") throw new Error("Unmerged or invalid index entry");
      return { mode: match[1], oid: match[2], file: match[4] };
    });
  const objects = execFileSync("git", ["cat-file", "--batch"], {
    cwd: root,
    input: entries.map(({ oid }) => oid).join("\n") + "\n",
    maxBuffer: 256 * 1024 * 1024,
  });
  let offset = 0;
  const indexed = new Map();
  for (const { mode, oid, file } of entries) {
    const end = objects.indexOf(10, offset);
    const header = objects.subarray(offset, end).toString();
    const match = /^([0-9a-f]+) blob (\d+)$/.exec(header);
    if (!match || match[1] !== oid || !["100644", "100755", "120000"].includes(mode))
      throw new Error("Unsupported index entry");
    const size = Number(match[2]);
    offset = end + 1;
    indexed.set(file, objects.subarray(offset, offset + size));
    offset += size + 1;
  }
  const findings = [];
  const display = (file) => {
    let safe = file.replaceAll(machinePath, "[machine-path]");
    for (const name of names)
      safe = safe.replaceAll(new RegExp(escapeRegExp(name), "gi"), "[private]");
    return safe;
  };
  for (const [file, bytes] of indexed) {
    const label = display(file);
    const text = bytes.toString("utf8");
    const body = searchableBody(file, text);
    const content = `${file}\n${body}`;
    const nameContent = `${file}\n${maskFalsePositives(file, body)}`.toLowerCase();
    // Do not echo matches: local names and machine paths must stay local.
    if (names.some((name) => nameContent.includes(name))) findings.push(`${label}: private name`);
    const paths = [...content.matchAll(machinePath)].map((match) => match[0]);
    const volumes = syntheticVolumeFixtures[file] ?? [];
    const forbiddenPath = paths.some(
      (path) =>
        !volumes.some((volume) => {
          const prefix = ["", "Volumes", volume].join("/");
          return (
            !path.split("/").includes("..") && (path === prefix || path.startsWith(`${prefix}/`))
          );
        }),
    );
    if (forbiddenPath) findings.push(`${label}: absolute home or volume path`);
    if (syntheticArtifactFixtures.has(file)) continue;
    const image = imageExtension.test(file);
    const binary =
      bytes.some((byte) => byte < 9 || (byte > 13 && byte < 32)) || /\ufffd/.test(text);
    const log = /(?:^|\/)logs?(?:\/|$)|\.(?:log|log\.\d+|har)$/i.test(file);
    const htmlDiff =
      /\.html?$/i.test(file) &&
      (/(?:diff|colour-moved|color-moved)/i.test(file) ||
        /(?:class=["'][^"']*\bdiff\b|diff --git |<title>[^<]*\bdiff\b)/i.test(text));
    if (log || htmlDiff || (image ? !assetFolder.test(file) : binary))
      findings.push(`${label}: evidence artifact`);
  }
  return findings;
}

if (process.argv[1] && import.meta.filename === resolve(process.argv[1])) {
  try {
    if (process.argv.length !== 2)
      throw new PublicationConfigError("Usage: node scripts/check-publication.mjs");
    // Without names the check cannot find private text, so an empty denylist fails.
    const names = publicationDenylist(process.cwd()).length;
    const findings = checkPublication(process.cwd());
    if (!names)
      findings.unshift(
        "no private names are loaded: set NUCLEUS_PUBLICATION_DENYLIST or add .publication-denylist",
      );
    if (findings.length) {
      console.error(
        `Publication check failed (${names} private name(s) loaded):\n${findings.join("\n")}`,
      );
      process.exitCode = 1;
    } else {
      console.log(`Publication check passed (${names} private name(s) loaded, Git index).`);
    }
  } catch (error) {
    const reason =
      error instanceof PublicationConfigError
        ? error.message
        : "could not read the tracked tree or local publication settings";
    console.error(`Publication check failed: ${reason}`);
    process.exitCode = 1;
  }
}
