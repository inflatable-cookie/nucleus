import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { z } from "zod";
import { createRustBoardTransport } from "../client/web/rust-board";
import { createRustApi, dispatchSnapshot } from "../client/web/rust-api";

const json = z.json();
type Json = z.infer<typeof json>;

// Literal paths, not a template: the affected selector matches the path names
// a test spells out, so a built-up name would hide each fixture from selection
// (asserted in test/test-affected.test.ts).
const FIXTURES = {
  list: "./fixtures/rust-list.json",
  detail: "./fixtures/rust-detail.json",
  history: "./fixtures/rust-history.json",
  planning: "./fixtures/rust-planning.json",
  settings: "./fixtures/rust-settings.json",
  next: "./fixtures/rust-next.json",
} as const;
type FixtureName = keyof typeof FIXTURES;

function fixture(name: FixtureName): Json {
  return json.parse(JSON.parse(readFileSync(new URL(FIXTURES[name], import.meta.url), "utf8")));
}

// A parser may deliberately ignore engine-only fields. Each omission is named
// here so adding a wire field cannot silently discard it in the board.
function droppedKeys(input: Json, output: Json | undefined, path = "$"): string[] {
  if (Array.isArray(input)) {
    if (input.length === 0 && output === undefined) return [path];
    return input.flatMap((value, i) =>
      droppedKeys(value, Array.isArray(output) ? output[i] : undefined, `${path}[]`),
    );
  }
  if (input === null || typeof input !== "object") return output === undefined ? [path] : [];
  const parsed =
    output !== null && typeof output === "object" && !Array.isArray(output) ? output : {};
  const entries = Object.entries(input);
  if (entries.length === 0 && output === undefined) return [path];
  return entries.flatMap(([key, value]) => droppedKeys(value, parsed[key], `${path}.${key}`));
}

void test("board parsers account for every field in the engine wire fixtures", async () => {
  const omissions = {
    // The list uses display state rather than dependency controls.
    // Identity origin belongs to the engine, not the board card.
    list: [
      "$[].dependencyEdits.setDependencies",
      "$[].dependencyEdits.setPrerequisiteWait",
      "$[].dependencyStatus.blocking",
      "$[].dependencyStatus.dependencies",
      "$[].dependencyStatus.prerequisiteWait",
      "$[].identity.origin_thread",
    ],
    // The digest, edit permissions and operator inbox flag are not rendered.
    // The board does not currently render prerequisite-wait details.
    detail: [
      "$.brief.digest[]",
      "$.dependencyEdits.setDependencies",
      "$.dependencyEdits.setPrerequisiteWait",
      "$.dependencyStatus.prerequisiteWait",
      "$.identity.origin_thread",
      "$.operatorInbox",
    ],
    // Raw journal detail is not shown; presentation contains the board events.
    history: ["$[].content.detail"],
    // The engine's plan idle flag (no now or next lane) is not rendered; the
    // board idle mark it once fed is retired (nucleus#2053).
    planning: ["$.idle"],
    settings: [],
    // The board takes dependency controls from commands.set_dependencies, and
    // queue priority from the list row. The watcher count is not rendered here.
    next: [
      "$.dependencyEdits.setDependencies",
      "$.dependencyEdits.setPrerequisiteWait",
      "$.dependencyStatus.blocking",
      "$.dependencyStatus.dependencies",
      "$.dependencyStatus.prerequisiteWait",
      "$.queuePriority",
      "$.watchers.count",
      "$.watchers.watching",
    ],
  };
  for (const name of ["list", "detail", "history", "planning", "settings", "next"] as const) {
    const raw = fixture(name);
    const fetcher: typeof fetch = async () => Response.json(raw);
    const board = createRustBoardTransport(fetcher);
    const api = createRustApi(fetcher);
    const signal = new AbortController().signal;
    const parsed = await {
      list: () => board.list(signal),
      detail: () => board.detail("wire-task", signal),
      history: () => board.history("wire-task", undefined, signal),
      planning: () => api.plan("fixture-product"),
      settings: () => api.domain(dispatchSnapshot, "dispatch"),
      next: () => board.next("report-cutover", signal),
    }[name]();
    assert.deepEqual(
      [...new Set(droppedKeys(raw, json.parse(parsed)))].sort((a, b) => a.localeCompare(b)),
      omissions[name]?.sort((a, b) => a.localeCompare(b)),
      `${name} drops engine fields`,
    );
  }
});

void test("the wire comparison catches nested fields discarded by a parser", () => {
  assert.deepEqual(droppedKeys({ nested: { known: 1, added: 2 } }, { nested: { known: 1 } }), [
    "$.nested.added",
  ]);
});

void test("the board keeps a report's acceptance and every unavailable command from the engine's next read", async () => {
  const raw = fixture("next");
  const fetcher: typeof fetch = async () => Response.json(raw);
  const next = await createRustBoardTransport(fetcher).next(
    "report-cutover",
    new AbortController().signal,
  );
  const sent = z.object({ commands: z.array(json) }).parse(raw).commands;
  assert.equal(next.phase, "report_ready");
  assert.equal(next.commands.length, sent.length, "no command in the capture is dropped");
  assert.ok(
    next.commands.some((command) => command.name === "done" && command.preflight === "pending"),
    "a delivered report offers acceptance as pending",
  );
  assert.ok(
    next.commands.some((command) => command.preflight === "unavailable"),
    "unavailable commands stay in the board's read",
  );
});
