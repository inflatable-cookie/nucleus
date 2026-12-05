import React, { type ReactNode } from "react";
import { Text, View } from "react-native";
import type { Milestone } from "../shared/contracts";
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
  const members = milestone.members.filter(
    (member) => member.state === "active",
  );
  const complete = members.filter(
    (member) => member.laneStatus === "done",
  ).length;
  const barrier = milestone.currentBarrier;
  const waits = {
    open_members: "Waiting for lanes",
    qa_admission: "Preparing QA",
    qa_running: "QA running",
    qa_report_ready: "QA report ready",
    qa_failed: "QA needs attention",
    operator_conversation: "Waiting for planner conversation",
  };
  const wait =
    (milestone.waitingState && waits[milestone.waitingState]) ??
    (milestone.status === "draft"
      ? "Draft"
      : milestone.status.replaceAll("_", " "));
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
            checkpoint: "Checkpoint",
          }[milestone.targetKind]
        }{" "}
        · {complete} of {members.length} lanes done · {wait}
      </Text>
      {barrier && (
        <Text
          style={meta}
        >{`Barrier ${barrier.attempt} · ${barrier.phase === "qa" ? "QA" : "Check-in"} · ${barrier.state}${barrier.verdict ? ` · ${barrier.verdict}` : ""}${barrier.pinSha ? ` · ${barrier.pinSha.slice(0, 12)}` : ""}${barrier.cause ? ` · ${barrier.cause.replaceAll("_", " ")}` : ""}`}</Text>
      )}
      {barrier?.qaResult?.faults?.map((fault, index) => (
        <Text key={index} style={{ ...meta, color: r.warning }}>
          {fault}
        </Text>
      ))}
      {barrier?.qaResult?.nextAction && (
        <Text style={meta}>{barrier.qaResult.nextAction}</Text>
      )}
      {children}
    </View>
  );
}
