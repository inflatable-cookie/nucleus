import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { z } from "zod";
import { createRustBoardTransport } from "../client/web/rust-board";
import { createRustApi, dispatchSnapshot } from "../client/web/rust-api";

const json = z.json();
type Json = z.infer<typeof json>;

function fixture(name: string): Json {
  return json.parse(
    JSON.parse(readFileSync(new URL(`./fixtures/rust-${name}.json`, import.meta.url), "utf8")),
  );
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
  };
  for (const name of ["list", "detail", "history", "planning", "settings"] as const) {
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
