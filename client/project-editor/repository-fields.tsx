import React from "react";
import { Text, View } from "react-native";
import { FieldCaption, type Colors } from "../controls";
import { space, type } from "../design";
import type { RepositorySettings } from "../../shared/board-contracts";

/**
 * The operator's per-repository settings on the Rust engine: the base branch is the
 * only one shown. QA (ruling 12), host choice (ruling 5) and merge commands (ruling 13)
 * are retired, so their fields and `repository.set` patches are gone.
 */
export function RepositoryFields({
  c,
  label,
  settings,
}: {
  c: Colors;
  label: string;
  settings: RepositorySettings | null;
}) {
  return (
    <View style={{ gap: space.sm }}>
      <View style={{ gap: space.xxs }}>
        <FieldCaption c={c} text="Base branch" />
        <Text
          accessibilityLabel={`Base branch for ${label}`}
          style={{ color: c.foreground, fontSize: type.body.fontSize }}
        >
          {settings?.base ?? "Unresolved"}
        </Text>
      </View>
    </View>
  );
}
