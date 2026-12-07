import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { mount, useNativeStubs } from "./support/render";
useNativeStubs();
const h = React.createElement;
const c = new Proxy({}, { get: () => "#000" }) as never;
const tick = () => new Promise((resolve) => setImmediate(resolve));
async function settle(probe: () => boolean) {
  for (let attempt = 0; attempt < 200; attempt++) {
    if (probe()) return;
    await tick();
  }
  assert.ok(probe(), "the condition never settled");
}

// ---- Native questions: the thread's own requests on the shared controls ---

test("a native question submit names why it is unavailable, and a failed answer is not confirmed", async () => {
  const { NativeQuestionAnswer, bindWebQuestions } = await import(
    "../client/native-questions"
  );
  const sent: unknown[] = [];
  const unbind = bindWebQuestions(async (agentId, requestId, answers) => {
    sent.push([agentId, requestId, answers]);
    throw new Error("Thread is no longer waiting");
  });
  try {
    const request = {
      id: "permission-1",
      questions: [
        {
          header: "Question 1",
          question: "Ship it?",
          options: ["release", "hold"],
        },
      ],
    };
    const ui = mount(
      h(NativeQuestionAnswer as never, {
        agentId: "worker",
        request,
        onAnswered() {},
        c,
      }),
    );
    assert.equal(
      ui.get("Submit answer").props.accessibilityState.disabled,
      true,
    );
    assert.equal(
      ui.get("Submit answer").props.accessibilityHint,
      "Answer every question first",
    );
    assert.equal(
      ui.get("Answer Question 1: release").props.accessibilityState.selected,
      false,
    );
    const pill = (alpha: number) => `rgba(0, 0, 0, ${alpha})`;
    assert.equal(
      ui.get("Answer Question 1: release").props.style.borderWidth,
      undefined,
      "options draw no border (nucleus#1909)",
    );
    assert.equal(
      ui.get("Answer Question 1: release").props.style.backgroundColor,
      pill(0.045),
      "an unchosen option rests as a soft pill",
    );
    ui.get("Answer Question 1: release").props.onHoverIn();
    assert.equal(
      ui.get("Answer Question 1: release").props.style.backgroundColor,
      pill(0.08),
      "hover steps the pill up",
    );
    ui.get("Answer Question 1: release").props.onHoverOut();
    ui.press("Answer Question 1: release");
    assert.equal(
      ui.get("Answer Question 1: release").props.accessibilityState.selected,
      true,
    );
    assert.equal(
      ui.get("Answer Question 1: release").props.style.backgroundColor,
      pill(0.145),
      "the chosen option takes the selected pill",
    );
    assert.equal(
      ui.get("Answer Question 1: hold").props.style.backgroundColor,
      pill(0.045),
      "the other option returns to rest",
    );
    ui.press("Submit answer");
    await settle(() =>
      ui.text().includes("Answer not confirmed: Thread is no longer waiting"),
    );
    assert.match(ui.text(), /Check the question before answering again\./);
    assert.deepEqual(sent, [
      ["worker", "permission-1", { "Question 1": "release" }],
    ]);
  } finally {
    unbind();
  }
});
