#!/usr/bin/env node
// Check local Markdown fragments using GitHub-style heading IDs.
import { execFileSync } from "node:child_process";
import { readFileSync, statSync } from "node:fs";
import path from "node:path";
import { Parser } from "commonmark";

const root = process.cwd();
const files = execFileSync(
  "git",
  ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "*.md"],
  { encoding: "utf8" },
)
  .split("\0")
  .filter(Boolean);
const parser = new Parser();
const cache = new Map();

function document(file) {
  if (cache.has(file)) return cache.get(file);
  const tree = parser.parse(
    readFileSync(file, "utf8").replace(/^---\s*\n[\s\S]*?\n(?:---|\.\.\.)\s*(?:\n|$)/, ""),
  );
  const anchors = new Set();
  const counts = new Map();
  const links = [];
  const walker = tree.walker();
  let event;
  let heading = null;
  while ((event = walker.next())) {
    const { node, entering } = event;
    if (node.type === "heading") {
      if (entering) heading = "";
      else {
        const slug = heading
          .trim()
          .toLowerCase()
          .replaceAll(/[^\p{L}\p{N}\p{M}_\- ]/gu, "")
          .replaceAll(" ", "-");
        let suffix = counts.get(slug) ?? 0;
        let id = suffix ? `${slug}-${suffix}` : slug;
        while (anchors.has(id)) id = `${slug}-${++suffix}`;
        counts.set(slug, suffix + 1);
        anchors.add(id);
        heading = null;
      }
    } else if (entering && heading !== null && ["text", "code"].includes(node.type)) {
      heading += node.literal;
    }
    if (entering && (node.type === "link" || node.type === "image")) links.push(node.destination);
    if (entering && (node.type === "html_inline" || node.type === "html_block")) {
      for (const match of node.literal.matchAll(/\b(?:id|name)\s*=\s*["']([^"']+)["']/gi))
        anchors.add(match[1]);
    }
  }
  const result = { anchors, links };
  cache.set(file, result);
  return result;
}

let errors = 0;
for (const file of files) {
  const source = path.resolve(root, file);
  for (const target of document(source).links) {
    if (/^(?:[a-z][\w+.-]*:|\/\/|\/)/i.test(target) || !target.includes("#")) continue;
    const hash = target.indexOf("#");
    let destination;
    let fragment;
    try {
      destination = decodeURIComponent(target.slice(0, hash).split("?")[0]);
      fragment = decodeURIComponent(target.slice(hash + 1));
    } catch {
      process.stderr.write(`${file}: invalid URL encoding in ${target}\n`);
      errors++;
      continue;
    }
    if (!fragment) continue;
    const resolved = destination ? path.resolve(path.dirname(source), destination) : source;
    if (!resolved.endsWith(".md")) continue;
    try {
      if (!statSync(resolved).isFile()) continue;
      if (document(resolved).anchors.has(fragment)) continue;
    } catch (error) {
      if (error.code === "ENOENT") continue; // The link check reports missing files.
      throw error;
    }
    process.stderr.write(`${file}: missing anchor ${target}\n`);
    errors++;
  }
}
if (errors) process.exitCode = 1;
else process.stdout.write("Documentation anchors check passed\n");
