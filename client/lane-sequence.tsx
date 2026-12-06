import React, { useState } from "react";
import { Text, View } from "react-native";
import { sequenceProgress } from "../shared/lane-sequence";
import type {
  LaneSequence,
  PeerTarget,
  SequenceAuthorizationAction,
} from "../shared/schema/lane-sequences";
import { Button, TextLink, muted, type Colors } from "./controls";
import { roles, space } from "./design";
import { errorText } from "./error-text";
import { rustPhaseLabels } from "./web/rust-board";

const stepLabels: Record<LaneSequence["steps"][number]["status"], string> = {
  pending: "Upcoming",
  active: "In progress",
  halted: "Halted",
  reached: "Reached",
  done: "Done",
};

export function PeerTargets({ targets, c }: { targets: PeerTarget[]; c: Colors }) {
  return targets.map((target) => {
    const { taskReference, state, reason } = target.progress;
    const id = target.type === "lead" ? target.leadId : target.taskId;
    const label =
      target.type === "lead"
        ? `${target.projectId} lead ${target.leadId}${taskReference ? ` → ${taskReference}` : ""}`
        : taskReference ?? `${target.projectId} task ${target.taskId}`;
    return (
      <Text key={`${target.type}/${target.projectId}/${id}`} style={muted(c)}>
        {label} · {state.replaceAll("_", " ")}{reason ? ` · ${reason}` : ""}
      </Text>
    );
  });
}

export function LaneSequenceProgress({
  sequence,
  c,
  onOpenTask,
}: {
  sequence: LaneSequence;
  c: Colors;
  onOpenTask?: (id: string) => void;
}) {
  const { wait, boundary, active } = sequenceProgress(sequence);
  const r = roles(c);
  return (
    <View accessibilityLabel="Lane sequence" style={{ gap: space.xs }}>
      <View style={{ gap: space.xxs }}>
        <Text
          style={{
            color:
              wait === "Halted" || sequence.status === "reached"
                ? r.warning
                : r.foreground,
            fontWeight: "600",
          }}
        >
          {wait}
        </Text>
        {active && <Text style={muted(c)}>Authorized up to {boundary}</Text>}
        {sequence.handoff && (
          <Text style={muted(c)}>Discuss in the planner thread</Text>
        )}
      </View>
      {sequence.steps.map((step) => {
        const waiting = step.leads.filter((lead) => !lead.taskId).length;
        const status =
          step.id === sequence.barrier &&
          (wait === "Paused" || wait === "Waiting for peer work")
            ? wait
            : stepLabels[step.status];
        return (
          <View
            key={step.id}
            style={{
              gap: space.xxs,
              paddingTop: space.xs,
              borderTopWidth: 1,
              borderColor: r.hairline,
            }}
          >
            <Text style={{ color: r.foreground }}>
              {step.type === "checkpoint" ? "Checkpoint" : "Stage"} ·{" "}
              {step.title}
            </Text>
            <Text style={muted(c)}>{status}</Text>
            {step.id === sequence.barrier &&
              (sequence.status === "reached" || sequence.status === "halted") &&
              step.instructions.trim() !== "" && (
                <Text style={{ color: r.foreground }}>
                  {step.instructions}
                </Text>
              )}
            {step.targets && <PeerTargets targets={step.targets} c={c} />}
            {step.leads.map(({ taskId }) => {
              if (!taskId) return null;
              const task = sequence.tasks[taskId];
              const text = task
                ? `${task.reference} · ${rustPhaseLabels[task.phase]}`
                : "Linked task · status unavailable";
              return onOpenTask ? (
                <TextLink
                  key={taskId}
                  c={c}
                  text={text}
                  onPress={() => onOpenTask(taskId)}
                />
              ) : (
                <Text key={taskId} style={muted(c)}>
                  {text}
                </Text>
              );
            })}
            {waiting > 0 && (
              <Text style={muted(c)}>
                {waiting} {waiting === 1 ? "lead" : "leads"} awaiting promotion
              </Text>
            )}
          </View>
        );
      })}
    </View>
  );
}

export function LaneSequenceControls({
  sequence,
  onChange,
  c,
}: {
  sequence: LaneSequence;
  onChange: (action: SequenceAuthorizationAction) => Promise<unknown>;
  c: Colors;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [submitted, setSubmitted] = useState("");
  const { action, boundary } = sequenceProgress(sequence);
  if (!action) return null;
  const key = JSON.stringify(action);
  const change = async () => {
    setBusy(true);
    setError("");
    try {
      await onChange(action);
      setSubmitted(key);
    } catch (failure) {
      setError(errorText(failure));
    } finally {
      setBusy(false);
    }
  };
  return (
    <View style={{ alignItems: "flex-start", gap: space.xxs }}>
      <Button
        c={c}
        text={action.kind === "revoke" ? "Revoke" : "Go ahead"}
        label={
          action.kind === "revoke"
            ? "Revoke sequence authorization"
            : `Go ahead up to ${boundary}`
        }
        disabled={busy || submitted === key}
        onPress={() => void change()}
      />
      {action.kind === "authorize" && (
        <Text style={muted(c)}>Authorize up to {boundary}</Text>
      )}
      {error && (
        <Text accessibilityRole="alert" style={{ color: roles(c).danger }}>
          {error}
        </Text>
      )}
    </View>
  );
}
