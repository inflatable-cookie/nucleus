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
const imageExtension = /\.(?:png|jpe?g|gif|webp|avif|ico|bmp|tiff?|svg)$/i;
const assetFolder = /^(?:(?:docs|engine)\/)?assets\//;
const machinePath =
  /(?<![\w./\\-])(?:file:\/\/(?:localhost)?\/?)?(?:\/(?:Users|Volumes|home|root|var\/root)\/[^\s\u0000"'`<>;,)}\]]+|[a-z]:[\\/]+(?:Users|Documents and Settings)[\\/]+[^\s"'<>]+)/gi;

class PublicationConfigError extends Error {}

// Decode one JSON string layer only in data files. Source escapes can describe
// regex syntax rather than a literal path and must retain their original meaning.
function searchableContent(file, text) {
  const content = [file, text];
  if (/\.json$/i.test(file)) {
    const strings = /"(?:[^"\\\u0000-\u001f]|\\(?:["\\/bfnrt]|u[\da-fA-F]{4}))*"/g;
    for (const match of text.matchAll(strings)) content.push(JSON.parse(match[0]));
  }
  return content.join("\n");
}

function localSetting(source, key) {
  const match = source.match(new RegExp(`^\\s*(?:export\\s+)?${key}\\s*=\\s*(.*?)\\s*$`, "m"));
  if (!match) return undefined;
  const raw = match[1];
  if ((raw.startsWith('"') && raw.endsWith('"')) || (raw.startsWith("'") && raw.endsWith("'")))
    return raw.slice(1, -1);
  return raw.replace(/\s+#.*$/, "").trim();
}

export function publicationDenylist(root, env = process.env) {
  const local = resolve(root, ".agents.local.env");
  const setting =
    env.NUCLEUS_PUBLICATION_DENYLIST ??
    (existsSync(local)
      ? localSetting(readFileSync(local, "utf8"), "NUCLEUS_PUBLICATION_DENYLIST")
      : undefined);
  const configured = setting?.trim();
  const path = resolve(root, configured || ".publication-denylist");
  if (!existsSync(path)) {
    if (configured) throw new PublicationConfigError("Configured publication denylist is missing");
    return [];
  }
  const source = readFileSync(path, "utf8");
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
      safe = safe.replaceAll(
        new RegExp(name.replaceAll(/[.*+?^${}()|[\]\\]/g, String.raw`\$&`), "gi"),
        "[private]",
      );
    return safe;
  };
  for (const [file, bytes] of indexed) {
    const label = display(file);
    const text = bytes.toString("utf8");
    const content = searchableContent(file, text);
    // Do not echo matches: local names and machine paths must stay local.
    if (names.some((name) => content.toLowerCase().includes(name)))
      findings.push(`${label}: private name`);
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
