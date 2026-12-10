import assert from "node:assert/strict";
import { test } from "node:test";
import React from "react";
import { milestoneSchema, planningPlanSnapshotSchema } from "../shared/board-contracts";
import { roadmapView } from "../shared/planning-tab";
import { mount, installNativeStubs } from "./support/render";

installNativeStubs();

const colors = new Proxy({}, { get: () => "#000" }) as never;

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
  assert.match(JSON.stringify(ui.get("Milestone Release")), /member/);
  assert.match(JSON.stringify(ui.get("Remaining")), /other/);
  assert.doesNotMatch(JSON.stringify(ui.get("Remaining")), /member/);
  assert.ok(ui.get("Milestone Old"));
});

void test("renders each status from Rust milestone HTTP projections and opens QA", async () => {
  const { readFileSync } = await import("node:fs");
  const { LaneMilestoneList } = await import("../client/lane-milestone-list");
  // Captured from the synthetic milestone lifecycle in the Rust service web tests.
  const wire: unknown = JSON.parse(
    readFileSync(new URL("./support/milestone-rust-projection.json", import.meta.url), "utf8"),
  );
  assert.ok(Array.isArray(wire));
  const milestones = wire.map((item: unknown) => milestoneSchema.parse(item));
  assert.deepEqual(
    milestones.map((item) => item.status),
    ["open", "qa", "ready", "settled", "cancelled"],
  );
  const opened: string[] = [];
  for (const milestone of milestones) {
    const lanes = milestone.members.map((member) => member.laneKey);
    const entries = lanes.map((lane) => ({ lane, note: "", horizon: "now" as const }));
    const base = roadmapView({ entries, unplanned: entries, lanes: [], leads: [] });
    const roadmap = {
      ...base,
      next: base.now,
      later: base.now,
      done: lanes.map((lane) => ({
        lane,
        title: lane,
        note: "",
        status: "done" as const,
        closedAt: null,
      })),
    };
    const ui = mount(
      React.createElement(LaneMilestoneList, {
        roadmap,
        milestones: [milestone],
        c: colors,
        onOpenTask: (id) => opened.push(id),
        renderMember: (member) => React.createElement("Text", null, member.laneKey),
        // eslint-disable-next-line react/no-children-prop -- the list uses a render function.
        children: (list) =>
          React.createElement(
            "View",
            null,
            list.milestones,
            React.createElement(
              "Text",
              { accessibilityLabel: "Remaining lanes" },
              JSON.stringify(list.roadmap),
            ),
          ),
      }),
    );
    const group = JSON.stringify(ui.get(`Milestone ${milestone.title}`));
    assert.match(group, new RegExp(milestone.status));
    const remaining = JSON.stringify(ui.get("Remaining lanes"));
    for (const member of milestone.members) {
      if (member.endedReason === "removed") {
        assert.doesNotMatch(group, new RegExp(member.laneKey));
        assert.match(remaining, new RegExp(member.laneKey));
      } else {
        assert.doesNotMatch(remaining, new RegExp(member.laneKey));
        assert.match(group, new RegExp(member.laneKey));
        assert.match(group, new RegExp(member.complete ? "Done" : "Not done"));
      }
    }
    if (milestone.qaTaskId) {
      ui.press(`QA task for ${milestone.title}`);
      assert.equal(opened.at(-1), milestone.qaTaskId);
    } else assert.equal(ui.query(`QA task for ${milestone.title}`), undefined);
  }
});
