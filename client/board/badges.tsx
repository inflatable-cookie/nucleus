import { Text, View } from "react-native";
import React from "react";
import { muted, type Colors } from "../controls";
import { plainCardText } from "./plain-text";
import type { BadgeTone } from "../../shared/badge-tones";
import { roles, space, toneSurface, type as typeScale, radius } from "../design";

/** The theme colour for a badge tone; neutral keeps the muted badge. */
function toneColor(tone: BadgeTone, c: Colors) {
  return tone === "danger"
    ? c.statusDanger
    : tone === "success"
      ? c.statusSuccess
      : tone === "warning"
        ? c.statusWarning
        : tone === "accent"
          ? c.accent
          : null;
}
/** A card badge: toned badges carry their colour on text and outline over the usual surface. */
export function Badge({
  label,
  tone,
  c,
  bold = false,
  a11y,
}: {
  label: string;
  tone: BadgeTone;
  c: Colors;
  bold?: boolean;
  a11y?: string;
}) {
  const color = toneColor(tone, c);
  // A toned badge reads by its tinted fill and coloured text, with no outline (nucleus#1540).
  return (
    <View
      accessible={Boolean(a11y)}
      accessibilityLabel={a11y ? plainCardText(a11y) : undefined}
      style={{
        maxWidth: "100%",
        paddingHorizontal: space.xs,
        paddingVertical: space.xxs / 2,
        borderRadius: radius.control,
        backgroundColor: color ? toneSurface(color, roles(c).raised) : roles(c).raised,
      }}
    >
      <Text
        numberOfLines={1}
        ellipsizeMode="tail"
        style={{
          ...muted(c),
          fontSize: typeScale.metadata.fontSize,
          ...(color ? { color } : {}),
          ...(bold ? { fontWeight: "600" as const } : {}),
        }}
      >
        {plainCardText(label)}
      </Text>
    </View>
  );
}
