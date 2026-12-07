import assert from "node:assert/strict";
import { test } from "node:test";
import React from "react";
import {
  milestoneSchema,
  planningPlanSnapshotSchema,
} from "../shared/board-contracts";
import { roadmapView } from "../shared/planning-tab";
import { mount, useNativeStubs } from "./support/render";

useNativeStubs();

test("shared list groups active milestone members and leaves other lanes in their horizons", async () => {
  const { LaneMilestoneList } = await import("../client/lane-milestone-list");
  const plan = planningPlanSnapshotSchema.parse({
    project: "alpha",
    version: 1,
    author: null,
    createdAt: null,
    entries: [
      { lane: "member", note: "", horizon: "now" },
      { lane: "other", note: "", horizon: "next" },
    ],
    savedEntries: [],
    milestones: [],
  });
  const milestone = milestoneSchema.parse({
    projectId: "alpha",
    id: "m1",
    revision: 1,
    title: "Release",
    scope: "",
    targetKind: "release",
    status: "qa_failed",
    waitingState: "qa_failed",
    members: [
      { laneKey: "member", state: "active", laneStatus: "open" },
      { laneKey: "other", state: "ended", laneStatus: "open" },
    ],
    currentBarrier: {
      attempt: 1,
      state: "closed",
      phase: "qa",
      verdict: "fail",
      qaResult: { verdict: "fail", faults: ["Tests failed"] },
    },
  });
  const roadmap = roadmapView({
    entries: plan.entries,
    unplanned: [],
    lanes: [],
    leads: [],
  });
  const colors = new Proxy({}, { get: () => "#000" }) as never;
  const ui = mount(
    React.createElement(LaneMilestoneList, {
      roadmap,
      milestones: [
        milestone,
        { ...milestone, id: "old", title: "Old", status: "settled" },
      ],
      c: colors,
      renderMember: (member, step) =>
        React.createElement("Text", null, step?.title ?? member.laneKey),
      children: (list) =>
        React.createElement(
          "View",
          null,
          list.milestones,
          React.createElement(
            "Text",
            { accessibilityLabel: "Remaining" },
            [...list.roadmap.now, ...list.roadmap.next]
              .map((step) => step.lane)
              .join(","),
          ),
        ),
    }),
  );
  assert.match(
    JSON.stringify(ui.get("Milestone Release")),
    /member.*Tests failed|Tests failed.*member/,
  );
  assert.match(JSON.stringify(ui.get("Remaining")), /other/);
  assert.doesNotMatch(JSON.stringify(ui.get("Remaining")), /member/);
  assert.equal(ui.query("Milestone Old"), undefined);
});
