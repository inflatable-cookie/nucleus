import { test } from "node:test";
import assert from "node:assert/strict";
import type { PipelineBoard, PipelineCard } from "../shared/pipeline-board";
import {
  inboxCounts,
  inboxSections,
  inboxViews,
  leadsCards,
  needsCards,
  papercutCards,
} from "../shared/inbox-board";

// Only the columns the inbox reads are filled; the rest stay empty.
const board = (cards: Partial<Record<keyof PipelineBoard["cards"], PipelineCard[]>>) =>
  ({
    counts: {},
    cards: {
      Triage: [],
      Decisions: [],
      Attention: [],
      Queued: [],
      Working: [],
      Review: [],
      Closing: [],
      ...cards,
    },
  }) as unknown as PipelineBoard;

const lead = (id: string, tags: string[] = []): PipelineCard =>
  ({
    kind: "lead",
    id,
    lanes: [],
    value: { id, title: id, tags },
  }) as unknown as PipelineCard;
const decision = (id: string, createdAt: string): PipelineCard =>
  ({
    kind: "decision",
    id,
    lanes: [],
    value: { id, createdAt },
  }) as unknown as PipelineCard;

test("the menu lists Planning, Needs you, Leads, Papercuts, Queue, Working, In review and Closing, with no Active entry", () => {
  assert.deepEqual(
    inboxViews.map((view) => view.id),
    ["planning", "needs", "leads", "papercuts", "queue", "working", "review", "closing"],
  );
  assert.deepEqual(
    inboxViews.map((view) => view.label),
    ["Planning", "Needs you", "Leads", "Papercuts", "Queue", "Working", "In review", "Closing"],
  );
  for (const view of inboxViews) assert.ok(view.icon, `${view.id} carries its own icon`);
});

test("Working, In review and Closing each list their own column, with their own counts", () => {
  const cards = board({
    Working: [decision("working", "2026-11-01T00:00:00.000Z")],
    Review: [decision("review", "2026-11-01T00:00:00.000Z")],
    Closing: [decision("closing", "2026-11-01T00:00:00.000Z")],
  });
  assert.deepEqual(
    inboxSections(cards, "working").map((section) => section.id),
    ["working"],
  );
  const [reviewSection] = inboxSections(cards, "review");
  assert.ok(reviewSection);
  assert.deepEqual(
    reviewSection.cards.map((card) => card.id),
    ["review"],
  );
  const [closingSection] = inboxSections(cards, "closing");
  assert.ok(closingSection);
  assert.deepEqual(
    closingSection.cards.map((card) => card.id),
    ["closing"],
  );
  const counts = inboxCounts(cards);
  assert.equal(counts.working, 1);
  assert.equal(counts.review, 1);
  assert.equal(counts.closing, 1);
  assert.ok(!("active" in counts), "no Active aggregate remains");
});

test("Leads and Papercuts split the Triage column by tag, each with its own total", () => {
  const triage = board({
    Triage: [lead("idea", ["idea"]), lead("cut", ["papercut"]), lead("plain")],
  });
  assert.deepEqual(
    leadsCards(triage).map((card) => card.id),
    ["idea", "plain"],
  );
  assert.deepEqual(
    papercutCards(triage).map((card) => card.id),
    ["cut"],
  );
  const counts = inboxCounts(triage);
  assert.equal(counts.leads, 2);
  assert.equal(counts.papercuts, 1);
  const [papercuts] = inboxSections(triage, "papercuts");
  assert.ok(papercuts);
  assert.equal(papercuts.label, "Papercuts");
  assert.deepEqual(
    papercuts.cards.map((card) => card.id),
    ["cut"],
  );
});

test("Needs you is one list, newest needing action first, across decisions", () => {
  const cards = board({
    Decisions: [
      decision("old-decision", "2026-11-01T00:00:00.000Z"),
      decision("new-decision", "2026-11-15T00:00:00.000Z"),
      decision("undated", ""),
    ],
  });
  assert.deepEqual(
    needsCards(cards).map((card) => card.id),
    ["new-decision", "old-decision", "undated"],
  );
  const [needs] = inboxSections(cards, "needs");
  assert.ok(needs);
  assert.equal(inboxSections(cards, "needs").length, 1, "one section, so no section headers");
  assert.equal(needs.label, "Needs you");
  assert.equal(inboxCounts(cards).needs, 3);
});
