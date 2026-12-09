import React, { useState } from "react";
import { Text, View } from "react-native";
import { Button, Field, LabelHelp, TextLink, muted, type Colors } from "./controls";
import { roles, space } from "./design";
import { errorText } from "./error-text";
const runwayStates: Record<import("../shared/schema/lanes").LaneRunway["state"], string> = {
  ready: "Ready",
  running: "Running",
  waiting_at_gate: "Waiting at gate",
  paused: "Paused",
  drained: "Drained",
};

export function LaneRunwayProgress({
  runway,
  c,
  onOpenTask,
  detail = false,
  onResume,
  onRefresh,
}: {
  runway: import("../shared/schema/lanes").LaneRunway;
  c: Colors;
  onOpenTask?: (id: string) => void;
  detail?: boolean;
  onResume?: (gateId: string, reason: string) => Promise<unknown>;
  onRefresh?: (gateId: string) => Promise<boolean>;
}) {
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [submitted, setSubmitted] = useState<string | null>(null);
  const current = runway.items.find((item) => item.status === "current");
  const resumeDisabled = busy || submitted === current?.id;
  const wave = runway.tasks.filter((task) =>
    ["queued", "working", "reviewing", "merging"].includes(task.phase),
  );
  const items = detail
    ? runway.items
    : runway.items.filter((item) => item.status === "pending").slice(0, 3);
  const refresh = async (gateId: string) => {
    if (!onRefresh) return;
    setBusy(true);
    try {
      if (await onRefresh(gateId)) {
        setSubmitted(null);
        setError("Lane refreshed. You can try resuming again.");
      } else {
        setError("Lane changed. Review its current state.");
      }
    } catch {
      setError("Could not refresh the lane. Try refreshing again before resuming.");
    } finally {
      setBusy(false);
    }
  };
  const resume = async () => {
    if (!onResume || !current) return;
    setBusy(true);
    setSubmitted(current?.id ?? null);
    setError("");
    try {
      await onResume(current.id, reason);
    } catch (error_) {
      setError(`${errorText(error_)} Checking the lane before another attempt.`);
      if (current) await refresh(current.id);
    } finally {
      setBusy(false);
    }
  };
  const taskLink = (task: (typeof runway.tasks)[number]) =>
    onOpenTask ? (
      <TextLink key={task.id} c={c} text={task.reference} onPress={() => onOpenTask(task.id)} />
    ) : (
      <Text key={task.id} style={muted(c)}>
        {task.reference}
      </Text>
    );
  return (
    <View accessibilityLabel="Lane runway" style={{ gap: space.xs }}>
      <Text style={{ color: roles(c).foreground, fontWeight: "600" }}>
        {runwayStates[runway.state]}
      </Text>
      {current && (
        <Text style={muted(c)}>
          {current.type === "phase" ? "Current phase" : "Current gate"} · {current.title}
        </Text>
      )}
      <View style={{ flexDirection: "row", flexWrap: "wrap", gap: space.sm }}>
        {current?.type === "gate" && (
          <LabelHelp c={c} label="Gate" text="This lane is at a gate." />
        )}
        {runway.stalled && (
          <LabelHelp c={c} label="Stalled" text="The planner has not acted on the lane wake." />
        )}
        {runway.churn && (
          <LabelHelp
            c={c}
            label="Churn"
            text="This phase has used at least eight tasks or four waves."
          />
        )}
      </View>
      <Text style={muted(c)}>Wave in flight · {wave.length}</Text>
      {wave.map(taskLink)}
      {items.map((item) => (
        <View key={item.id} style={{ gap: space.xxs }}>
          <Text style={{ color: roles(c).foreground }}>
            {detail
              ? `${item.status === "done" ? "Done" : item.status === "current" ? "Current" : "Pending"} · `
              : "Next · "}
            {item.title}
          </Text>
          {detail && item.intent && <Text style={muted(c)}>{item.intent}</Text>}
          {detail && runway.tasks.filter((task) => task.phaseId === item.id).map(taskLink)}
        </View>
      ))}
      {detail && runway.history.length > 0 && (
        <View style={{ gap: space.xxs }}>
          <Text style={{ color: roles(c).foreground, fontWeight: "600" }}>Edit history</Text>
          {runway.history.map((edit, index) => (
            <Text key={`${edit.atMs}-${index}`} style={muted(c)}>
              {edit.actor} · {new Date(edit.atMs).toLocaleString()} · {edit.summary}
            </Text>
          ))}
        </View>
      )}
      {detail &&
        onResume &&
        runway.state === "waiting_at_gate" &&
        current?.type === "gate" &&
        current.kind && (
          <View style={{ gap: space.xs }}>
            <Field
              c={c}
              label="Reason for resuming"
              value={reason}
              onChange={setReason}
              disabled={resumeDisabled}
            />
            <Button
              c={c}
              text="Resume"
              label="Resume lane at gate"
              disabled={resumeDisabled}
              armedTestID="resume-armed"
              onPress={() => void resume()}
            />
          </View>
        )}
      {submitted && !busy && current?.id === submitted && onRefresh && (
        <Button
          c={c}
          text="Refresh lane"
          label="Refresh lane after resume"
          onPress={() => void refresh(submitted)}
        />
      )}
      {error && (
        <Text accessibilityRole="alert" style={{ color: roles(c).danger }}>
          {error}
        </Text>
      )}
    </View>
  );
}
