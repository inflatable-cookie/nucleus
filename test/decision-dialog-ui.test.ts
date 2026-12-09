import { basicTheme, waitFor } from "./support/fixtures";
import type { DecisionView } from "../shared/schema/decisions";
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { JSDOM } from "jsdom";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { mount, required, installNativeStubs } from "./support/render";

installNativeStubs();
const h = React.createElement;
// Distinct surface steps prove a choice does not rest on the panel's own fill.
const theme = basicTheme;
const c = theme as never;
/** The soft pill: a foreground wash at the `pillWash` step (nucleus#1909). */
const pill = (alpha: number) => `rgba(240, 240, 240, ${alpha})`;
const base: DecisionView = {
  id: "decision",
  version: 1,
  question: "Choose",
  choices: [
    { id: "one", label: "First", consequence: "First consequence" },
    { id: "two", label: "Second", consequence: "Second consequence" },
  ],
  recommended: "First",
  options: [],
  askedBy: { agentId: "thread", project: null },
  askerLabel: "Planner",
  links: { tasks: [], leads: [], papercuts: [] },
  status: "open",
  answer: null,
  createdAt: "2026-01-01T00:00:00Z",
  updatedAt: "2026-01-01T00:00:00Z",
  projectKey: null,
};

async function setup(decision: DecisionView, inline = true, canAnswer = true) {
  const { DecisionDialog } = await import("../client/records/decision-dialog");
  const answers: Record<string, unknown>[] = [];
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: async (method: string, input: unknown) => {
          if (method === "decision.get") return decision;
          if (method === "decision.answer") {
            answers.push(input as Record<string, unknown>);
            return decision;
          }
          throw new Error(method);
        },
        children: h(DecisionDialog, {
          id: decision.id,
          compact: false,
          canAnswer,
          busy: false,
          act: async (fn) => {
            await fn();
          },
          recordNotice: null,
          setRecordNotice: () => {},
          onOpenDecision: () => {},
          onOpenTask: () => {},
          onClose: () => {},
          c,
          inline,
        }),
      }),
    }),
  );
  await waitFor(
    () => Boolean(ui.query("Operator answer") || ui.query("Use option: First, recommended")),
    4000,
    "decision detail",
  );
  return {
    ui,
    answers,
    close: () => {
      ui.update(h("View"));
      client.clear();
    },
  };
}

void test("decision choice, editable answer and replacement", async () => {
  const { ui, answers, close } = await setup(base);
  try {
    assert.equal(ui.get("Answer").props.disabled, true);
    assert.doesNotMatch(ui.text(), /Links|None/);
    ui.press("Use option: First, recommended");
    assert.equal(ui.get("Use option: First, recommended").props.accessibilityState.checked, true);
    assert.equal(ui.get("Operator answer").props.value, "First");
    ui.press("Answer");
    await waitFor(() => answers.length === 1, 4000, "option answer");
    assert.equal(required(answers[0], "the option answer").optionId, "one");
    ui.press("Use option: First, recommended");
    ui.type("Operator answer", "First with changes");
    assert.match(ui.text(), /Edited/);
    ui.press("Use option: Second");
    assert.ok(ui.query("Replace your answer?"));
    ui.press("Keep mine");
    ui.press("Answer");
    await waitFor(() => answers.length === 2, 4000, "custom answer");
    const custom = required(answers[1], "the custom answer");
    assert.equal(custom.answer, "First with changes");
    assert.equal(custom.basedOnOptionId, "one");
  } finally {
    close();
  }
});

void test("planner pairings cannot answer decisions", async () => {
  const { ui, answers, close } = await setup(base, true, false);
  try {
    assert.equal(ui.query("Operator answer"), undefined);
    assert.equal(ui.query("Answer"), undefined);
    assert.equal(ui.get("Use option: First, recommended").props.disabled, true);
    assert.equal(answers.length, 0);
  } finally {
    close();
  }
});

void test("choice cards are borderless soft pills in both the modal and inline detail", async () => {
  for (const inline of [true, false]) {
    const mode = inline ? "inline" : "modal";
    const { ui, close } = await setup(base, inline);
    try {
      const first = () => ui.get("Use option: First, recommended");
      assert.equal(first().props.style.borderWidth, undefined, `${mode}: no border at rest`);
      assert.equal(
        first().props.style.backgroundColor,
        pill(0.045),
        `${mode}: the choice rests on the pill fill, not the panel's raised step`,
      );
      first().props.onHoverIn();
      assert.equal(
        first().props.style.backgroundColor,
        pill(0.08),
        `${mode}: hover steps the pill up`,
      );
      first().props.onHoverOut();
      assert.equal(first().props.style.backgroundColor, pill(0.045));
      ui.press("Use option: Second");
      assert.equal(
        ui.get("Use option: Second").props.style.backgroundColor,
        pill(0.145),
        `${mode}: the chosen card takes the selected pill`,
      );
      assert.equal(ui.get("Use option: Second").props.accessibilityState.checked, true);
      assert.equal(
        first().props.style.backgroundColor,
        pill(0.045),
        `${mode}: the other card keeps the resting pill`,
      );
      ui.get("Use option: Second").props.onHoverIn();
      assert.equal(
        ui.get("Use option: Second").props.style.backgroundColor,
        pill(0.145),
        `${mode}: hovering the chosen card keeps it selected`,
      );
    } finally {
      close();
    }
  }
});

void test("gate answers stay read-only and use their option", async () => {
  const { ui, answers, close } = await setup({ ...base, gate: true });
  try {
    assert.equal(ui.get("Operator answer").props.editable, false);
    ui.press("Use option: Second");
    ui.press("Answer");
    await waitFor(() => answers.length === 1, 4000, "gate answer");
    assert.equal(required(answers[0], "the option answer").optionId, "two");
  } finally {
    close();
  }
});

void test("answered decisions mark the choice and retain answer metadata", async () => {
  const { ui, close } = await setup({
    ...base,
    status: "answered",
    answer: {
      optionId: "two",
      text: "Second",
      answeredBy: "operator via T3 Inbox",
      answeredAt: "2026-01-01T00:00:00Z",
      relayed: null,
      note: "A note",
    },
  });
  try {
    assert.equal(ui.get("Use option: Second").props.accessibilityState.checked, true);
    assert.match(ui.text(), /Chosen/);
    assert.match(ui.text(), /Inbox/);
    assert.match(ui.text(), /A note/);
    assert.equal(ui.query("Operator answer"), undefined);
  } finally {
    close();
  }
});

void test("Enter on an unselected card selects it and never submits another choice", async () => {
  const { ui, answers, close } = await setup(base);
  try {
    ui.get("Use option: First, recommended").props.onKeyDown({
      key: " ",
      preventDefault() {},
    });
    assert.equal(ui.get("Operator answer").props.value, "First");
    const second = ui.get("Use option: Second");
    second.props.onKeyDown({ key: "Enter", preventDefault() {} });
    // React Native Web presses the card again on the Enter keyup.
    ui.get("Use option: Second").props.onPress();
    assert.equal(ui.get("Operator answer").props.value, "Second");
    assert.equal(ui.get("Use option: Second").props.accessibilityState.checked, true);
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(answers.length, 0);
    ui.get("Use option: Second").props.onKeyDown({
      key: "Enter",
      preventDefault() {},
    });
    ui.get("Use option: Second").props.onPress();
    await waitFor(() => answers.length === 1, 4000, "keyboard answer");
    assert.equal(required(answers[0], "the option answer").optionId, "two");
  } finally {
    close();
  }
});

void test("arrow keys move focus and Enter submits the selected choice", async () => {
  const { ui, answers, close } = await setup(base);
  try {
    let focused = false;
    const first = ui.get("Use option: First, recommended");
    const dom = new JSDOM(
      '<div><button role="radio"></button><button role="radio"></button></div>',
    );
    const radios = dom.window.document.querySelectorAll("button");
    required(radios[1], "the second radio").focus = () => {
      focused = true;
    };
    first.props.onKeyDown({ key: "ArrowDown", preventDefault() {}, currentTarget: radios[0] });
    assert.equal(focused, true);
    ui.get("Use option: Second").props.onKeyDown({
      key: " ",
      preventDefault() {},
    });
    assert.equal(ui.get("Operator answer").props.value, "Second");
    ui.get("Use option: Second").props.onKeyDown({
      key: "Enter",
      preventDefault() {},
    });
    await waitFor(() => answers.length === 1, 4000, "keyboard answer");
    assert.equal(required(answers[0], "the option answer").optionId, "two");
  } finally {
    close();
  }
});
