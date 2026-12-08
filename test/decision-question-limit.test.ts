import { decisionViewSchema } from "../shared/schema/decisions";
import test from "node:test";
import assert from "node:assert/strict";
import { z } from "zod";

import { errorText, readErrorText, storedBoardErrorText } from "../client/error-text";

const CLIP_MARKER = "\u2026[question clipped to 4000 characters; see details]";

function parseDecisionView(question: string, details: string | null = null) {
  return decisionViewSchema.parse({
    id: "dec-1",
    version: 1,
    question,
    details,
    askedBy: { agentId: "planner", project: null },
    links: { tasks: [], leads: [], papercuts: [] },
    status: "open",
    createdAt: "2026-10-01T00:00:00.000Z",
    updatedAt: "2026-10-01T00:00:00.000Z",
    stale: false,
    askerLabel: "planner",
  });
}

test("1141-3 the header's read error renders as plain text naming the read", () => {
  const field = z.object({ question: z.string().trim().min(1).max(4000) });
  let refusal: unknown;
  try {
    field.parse({ question: "x".repeat(5000) });
    assert.fail("the over-long question must refuse");
  } catch (error) {
    refusal = error;
  }
  const oneLine = errorText(refusal);
  assert.match(oneLine, /^question: /);
  assert.doesNotMatch(oneLine, /"origin"/, "never a raw schema dump");
  assert.equal(readErrorText("Decisions", refusal), `Decisions failed to load: ${oneLine}`);
  assert.equal(
    readErrorText("Board state", new Error("no connection")),
    "Board state failed to load: no connection",
  );
  // A stored board error may itself be a serialised refusal from before the
  // header formatted refusals; it renders as the same one line.
  const raw = JSON.stringify((refusal as z.ZodError).issues);
  assert.ok(raw.startsWith("["), "the stored shape is the raw issues dump");
  assert.equal(storedBoardErrorText(raw), `Board state needs attention: ${oneLine}`);
  assert.equal(storedBoardErrorText("no connection"), "Board state needs attention: no connection");
});

test("1141-4 the view clips over-long questions at a word boundary with a marker and keeps details", () => {
  assert.equal(parseDecisionView("Short?").question, "Short?");
  assert.equal(
    parseDecisionView("x".repeat(4000)).question.length,
    4000,
    "a question at the limit passes through",
  );
  const words = "word ".repeat(1500).trim();
  const clipped = parseDecisionView(words, "Existing note");
  assert.ok(clipped.question.length <= 4000);
  assert.ok(
    clipped.question.endsWith(`word${CLIP_MARKER}`),
    "the cut lands on a word boundary with a marker",
  );
  assert.equal(clipped.details, `${words}\n\nExisting note`);
  const solidQuestion = "x".repeat(5000);
  const solid = parseDecisionView(solidQuestion);
  assert.ok(solid.question.length <= 4000);
  assert.ok(solid.question.endsWith(CLIP_MARKER), "a wordless run is hard-cut with a marker");
  assert.equal(solid.details, solidQuestion);
});
