import assert from "node:assert/strict";
import { test } from "node:test";
import React from "react";
import { milestoneSchema, planningPlanSnapshotSchema } from "../shared/board-contracts";
import { roadmapView } from "../shared/planning-tab";
import { mount, installNativeStubs } from "./support/render";

installNativeStubs();

void test("shared list groups active milestone members and leaves other lanes in their horizons", async () => {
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
    status: "open",
    qaTaskId: "qa-1",
    members: [
      { laneKey: "member", state: "active", laneStatus: "open", complete: false },
      { laneKey: "other", state: "ended", laneStatus: "open", complete: false },
    ],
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
      milestones: [milestone, { ...milestone, id: "old", title: "Old", status: "settled" }],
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
            [...list.roadmap.now, ...list.roadmap.next].map((step) => step.lane).join(","),
          ),
        ),
    }),
  );
  assert.match(
    JSON.stringify(ui.get("Milestone Release")),
    /member.*QA needs attention|QA needs attention.*member/,
  );
  assert.match(JSON.stringify(ui.get("Remaining")), /other/);
  assert.doesNotMatch(JSON.stringify(ui.get("Remaining")), /member/);
  assert.equal(ui.query("Milestone Old"), undefined);
});
