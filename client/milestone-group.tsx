import type { ReactNode } from "react";
import { Text, View } from "react-native";
import type { Milestone } from "../shared/board-contracts";
import type { Colors } from "./controls";
import { radius, roles, space, type } from "./design";

export function MilestoneGroup({
  milestone,
  c,
  children,
}: {
  milestone: Milestone;
  c: Colors;
  children: ReactNode;
}) {
  const r = roles(c);
  const members = milestone.members.filter((member) => member.state === "active");
  const complete = members.filter((member) => member.complete).length;
  const wait = {
    open: milestone.qaTaskId ? "QA needs attention" : "Waiting for lanes",
    qa: milestone.qaTaskId ? "QA in progress" : "Preparing QA",
    ready: "Waiting for planner conversation",
    settled: "Settled",
    cancelled: "Cancelled",
  }[milestone.status];
  const meta = {
    color: r.muted,
    fontSize: type.metadata.fontSize,
    lineHeight: type.metadata.lineHeight,
  };
  return (
    <View
      accessibilityLabel={`Milestone ${milestone.title}`}
      style={{
        gap: space.xs,
        padding: space.sm,
        borderRadius: radius.panel,
        backgroundColor: r.section,
      }}
    >
      <Text
        accessibilityRole="header"
        style={{
          color: r.foreground,
          fontSize: type.body.fontSize,
          lineHeight: type.body.lineHeight,
          fontWeight: "600",
        }}
      >
        {milestone.title}
      </Text>
      <Text style={meta}>
        {
          {
            milestone_qa: "Milestone QA",
            release: "Release",
          }[milestone.targetKind]
        }{" "}
        · {complete} of {members.length} lanes done · {wait}
      </Text>
      {children}
    </View>
  );
}
