import { test } from "node:test";
import assert from "node:assert/strict";
import {
  generatedProjectBadge,
  isDarkSurface,
  projectBadgeMapSchema,
  projectBadgeWebStyle,
  repositoryBadgeMapSchema,
} from "../shared/t3/project-badge";

/**
 * nucleus#1450: a board card's generated T3 badge matches the installed T3 nightly's
 * `ProjectMonogram` (renderer `t3code-0.1.12-nightly.20261120.4994`). The parity table
 * below was produced by running that renderer's own minified `c`/`l`/`u`/`d` functions
 * from the installed app bundle on these titles; the module's rules must reproduce every row.
 */
const PARITY: Array<[title: string, monogram: string, color: string]> = [
  ["biock-aase", "BA", "fuchsia"],
  ["ncock-iase", "NI", "blue"],
  ["bgock-pase", "BP", "pink"],
  ["Biock Aase", "BA", "teal"],
  ["💡 idea", "IA", "sky"],
  ["", "PR", "fuchsia"],
  ["  ", "PR", "fuchsia"],
  ["ß-test", "SS", "teal"],
  ["Project 42 alpha", "PA", "amber"],
  ["x", "XX", "indigo"],
  ["Ａｂｃ１２ ｔｅｓｔ", "A1", "cyan"],
  ["İstanbul-app", "İA", "amber"],
  ["ΣΊΣΥΦΟΣ", "ΣΣ", "red"],
  ["a1b2c3", "A1", "green"],
  ["zz 9 y", "ZY", "green"],
  ["é-cafe", "ÉC", "blue"],
];

void test("the renderer rules reproduce the installed nightly's monograms and colours", () => {
  for (const [title, monogram, color] of PARITY) {
    assert.deepEqual(
      generatedProjectBadge(title),
      { monogram, color },
      `badge for ${JSON.stringify(title)}`,
    );
  }
});

void test("the monogram takes the second character from a later number, else the last run", () => {
  assert.equal(generatedProjectBadge("alpha9 beta").monogram, "A9");
  assert.equal(generatedProjectBadge("solo").monogram, "SO");
  assert.equal(generatedProjectBadge("a").monogram, "AA");
  assert.equal(generatedProjectBadge("---").monogram, "PR");
});

void test("the palette keeps the renderer's order and light and dark text values", () => {
  const badge = generatedProjectBadge("biock-aase");
  assert.equal(badge.color, "fuchsia");
  assert.deepEqual(projectBadgeWebStyle(badge, false), {
    color: "rgb(200, 0, 222)",
    backgroundColor: "rgba(200, 0, 222, 0.14)",
  });
  assert.deepEqual(projectBadgeWebStyle(badge, true), {
    color: "rgb(237, 106, 255)",
    backgroundColor: "rgba(237, 106, 255, 0.14)",
  });
});

void test("dark and light surfaces pick the matching text value", () => {
  assert.equal(isDarkSurface("#111318"), true);
  assert.equal(isDarkSurface("#f6f7f9"), false);
  assert.equal(isDarkSurface("not-a-colour"), true);
});

void test("the wire schema accepts only a palette colour and a bounded monogram", () => {
  assert.ok(
    projectBadgeMapSchema.safeParse({
      "t3code:env-a": { "/repo": { monogram: "BA", color: "fuchsia" } },
    }).success,
  );
  assert.equal(
    projectBadgeMapSchema.safeParse({
      h: { "/repo": { monogram: "BA", color: "mauve" } },
    }).success,
    false,
  );
  assert.equal(
    projectBadgeMapSchema.safeParse({
      h: { "/repo": { monogram: "", color: "blue" } },
    }).success,
    false,
  );
  assert.ok(
    repositoryBadgeMapSchema.safeParse({
      "/repo": { monogram: "BA", color: "fuchsia" },
    }).success,
  );
  assert.equal(
    repositoryBadgeMapSchema.safeParse({
      "/repo": { monogram: "BA", color: "mauve" },
    }).success,
    false,
  );
  assert.equal(
    repositoryBadgeMapSchema.safeParse({
      "/repo": { monogram: "", color: "blue" },
    }).success,
    false,
  );
});
