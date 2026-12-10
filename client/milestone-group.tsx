import type { ReactNode } from "react";
import { Pressable, Text, View } from "react-native";
import type { Milestone } from "../shared/board-contracts";
import type { Colors } from "./controls";
import { radius, roles, space, type } from "./design";

export function MilestoneGroup({
  milestone,
  c,
  children,
  onOpenTask,
}: {
  milestone: Milestone;
  c: Colors;
  children: ReactNode;
  onOpenTask?: (id: string) => void;
}) {
  const r = roles(c);
  const qaTaskId = milestone.qaTaskId;
  const members = milestoneMembers(milestone);
  const complete = members.filter((member) => member.complete).length;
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
        {milestone.status} · {complete} of {members.length} lanes done
      </Text>
      {qaTaskId && onOpenTask && (
        <Pressable
          accessibilityRole="button"
          accessibilityLabel={`QA task for ${milestone.title}`}
          onPress={() => onOpenTask(qaTaskId)}
        >
          <Text style={{ ...meta, color: c.accent }}>QA task</Text>
        </Pressable>
      )}
      {children}
    </View>
  );
}

/** Current members, including the members ended by closing the milestone. */
export function milestoneMembers(milestone: Milestone) {
  return milestone.members.filter(
    (member) =>
      member.state === "active" ||
      member.endedReason === "settled" ||
      member.endedReason === "cancelled",
  );
}
