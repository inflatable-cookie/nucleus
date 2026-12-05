import React, { useState } from "react";
import { Text, TextInput, View } from "react-native";
import type { DecisionView } from "../../shared/contracts";
import {
  checkinChoiceLabels,
  type CheckinChoice,
} from "../../shared/schema/lane-sequences";
import { Button, muted, useCardFill, type Colors } from "../controls";
import { roles, radius, space, type } from "../design";
import { errorText } from "../error-text";

export function CheckinCard({
  decision,
  checkin,
  onAnswer,
  c,
}: {
  decision: Pick<DecisionView, "question" | "projectName" | "projectKey">;
  checkin: NonNullable<DecisionView["checkin"]>;
  onAnswer: (
    optionId: CheckinChoice,
    reason: string | null,
  ) => Promise<unknown>;
  c: Colors;
}) {
  const fill = useCardFill(c);
  const r = roles(c);
  const [redirecting, setRedirecting] = useState(false);
  const [direction, setDirection] = useState("");
  const [busy, setBusy] = useState(false);
  const [answered, setAnswered] = useState<CheckinChoice | null>(null);
  const [error, setError] = useState("");
  const ready = Boolean(checkin.summary && checkin.recommendation);
  const answer = async (option: CheckinChoice) => {
    if (!ready || busy || answered) return;
    setError("");
    setBusy(true);
    try {
      await onAnswer(option, option === "redirect" ? direction.trim() : null);
      setAnswered(option);
    } catch (failure) {
      setError(errorText(failure));
    } finally {
      setBusy(false);
    }
  };
  return (
    <View
      accessibilityLabel={`Check-in for ${decision.projectName ?? decision.projectKey ?? checkin.lane}`}
      style={{
        padding: space.sm,
        gap: space.xs,
        borderRadius: radius.panel,
        backgroundColor: fill,
      }}
    >
      <Text
        accessibilityRole="header"
        style={{ color: r.foreground, fontWeight: "600" }}
      >
        {decision.question}
      </Text>
      {decision.projectName && (
        <Text style={muted(c)}>{decision.projectName}</Text>
      )}
      {ready ? (
        <Text selectable style={{ color: r.foreground, ...type.body }}>
          {checkin.summary}
        </Text>
      ) : (
        <Text style={muted(c)}>The planner is preparing the handoff.</Text>
      )}
      {checkin.recommendation && (
        <Text style={muted(c)}>
          Recommended · {checkinChoiceLabels[checkin.recommendation]}
        </Text>
      )}
      {answered ? (
        <Text accessibilityLiveRegion="polite" style={muted(c)}>
          Recorded {checkinChoiceLabels[answered].toLowerCase()}
        </Text>
      ) : (
        ready &&
        (redirecting ? (
          <View style={{ gap: space.xs }}>
            <TextInput
              autoFocus
              multiline
              editable={!busy}
              accessibilityLabel="Direction for the planner"
              placeholder="Direction for the planner"
              placeholderTextColor={r.muted}
              value={direction}
              onChangeText={setDirection}
              style={{
                color: r.foreground,
                backgroundColor: r.section,
                borderColor: r.hairline,
                borderWidth: 1,
                borderRadius: radius.control,
                padding: space.xs,
                ...type.body,
              }}
            />
            <View
              style={{ flexDirection: "row", flexWrap: "wrap", gap: space.xs }}
            >
              <Button
                c={c}
                text="Send direction"
                disabled={busy || !direction.trim()}
                selected
                onPress={() => void answer("redirect")}
              />
              <Button
                c={c}
                text="Cancel"
                disabled={busy}
                onPress={() => setRedirecting(false)}
              />
            </View>
          </View>
        ) : (
          <View
            style={{ flexDirection: "row", flexWrap: "wrap", gap: space.xs }}
          >
            <Button
              c={c}
              text="Continue"
              disabled={busy}
              selected={checkin.recommendation === "continue"}
              onPress={() => void answer("continue")}
            />
            <Button
              c={c}
              text="Redirect"
              disabled={busy}
              selected={checkin.recommendation === "redirect"}
              onPress={() => {
                setError("");
                setRedirecting(true);
              }}
            />
            <Button
              c={c}
              text="Pause"
              disabled={busy}
              selected={checkin.recommendation === "pause"}
              onPress={() => void answer("pause")}
            />
          </View>
        ))
      )}
      {error && (
        <Text accessibilityRole="alert" style={{ color: r.danger }}>
          {error}
        </Text>
      )}
    </View>
  );
}
