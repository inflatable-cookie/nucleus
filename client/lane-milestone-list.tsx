import React, { type ReactNode } from "react";
import type { Milestone } from "../shared/board-contracts";
import type { Roadmap, RoadmapStep } from "../shared/planning-tab";
import type { Colors } from "./controls";
import { MilestoneGroup } from "./milestone-group";

/** Shared membership and ordering, with each plan view supplying its own layout. */
export function LaneMilestoneList({
  roadmap,
  milestones,
  c,
  renderMember,
  memberSteps,
  children,
}: {
  roadmap: Roadmap;
  milestones: readonly Milestone[];
  c: Colors;
  renderMember: (
    member: Milestone["members"][number],
    step: RoadmapStep | undefined,
  ) => ReactNode;
  memberSteps?: (milestone: Milestone) => RoadmapStep[];
  children: (list: { milestones: ReactNode; roadmap: Roadmap }) => ReactNode;
}) {
  const active = milestones.filter(
    (item) => item.status !== "settled" && item.status !== "cancelled",
  );
  const grouped = new Set(
    active.flatMap((item) =>
      item.members
        .filter((member) => member.state === "active")
        .map((member) => member.laneKey),
    ),
  );
  const steps = [
    ...roadmap.now,
    ...roadmap.next,
    ...roadmap.later,
    ...roadmap.unplanned,
  ];
  const ungrouped = <T extends { lane: string }>(items: T[]) =>
    items.filter((item) => !grouped.has(item.lane));
  const groups = active.map((milestone) => (
    <MilestoneGroup key={milestone.id} milestone={milestone} c={c}>
      {(() => {
        const members = milestone.members.filter(
          (member) => member.state === "active",
        );
        const orderedSteps = memberSteps?.(milestone);
        const ordered = orderedSteps
          ? orderedSteps.flatMap((step) =>
              members
                .filter((member) => member.laneKey === step.lane)
                .map((member) => ({ member, step })),
            )
          : members.map((member) => ({
              member,
              step: steps.find((step) => step.lane === member.laneKey),
            }));
        return ordered.map(({ member, step }) => (
          <React.Fragment key={member.laneKey}>
            {renderMember(member, step)}
          </React.Fragment>
        ));
      })()}
    </MilestoneGroup>
  ));
  return (
    <>
      {children({
        milestones: groups,
        roadmap: {
          now: ungrouped(roadmap.now),
          next: ungrouped(roadmap.next),
          later: ungrouped(roadmap.later),
          unplanned: ungrouped(roadmap.unplanned),
          done: ungrouped(roadmap.done),
        },
      })}
    </>
  );
}
