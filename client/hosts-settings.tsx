import React from "react";
import { Text, View } from "react-native";
import { Button, Section, muted, row, sectionCard, type Colors } from "./controls";
import { radius, roles, space, type } from "./design";
import { errorText } from "./error-text";
import type * as api from "../shared/board-contracts";

/**
 * Settings → Hosts: one status card for the engine's one host (Spec 070
 * ruling 5). Host removal, the default-host picker, heartbeat, dependents
 * and capacity fields were retired with `host.remove` (nucleus#2021); the
 * Rust engine has exactly one host and nothing to remove or default. The
 * card keeps the running endpoint beside the next-start distinction Spec 070
 * ruling 17 requires: a differing saved endpoint, or no saved override.
 */
export type HostList = { hosts: api.HostView[] };
type HostView = api.HostView;

const small = (c: Colors) => ({
  ...muted(c),
  fontSize: type.metadata.fontSize,
  lineHeight: type.metadata.lineHeight,
});
const STATE_TEXT: Record<HostView["state"], string> = {
  online: "Online",
  offline: "Offline",
  unknown: "Unknown",
};

function Detail({ c, label, value }: { c: Colors; label: string; value: string }) {
  const r = roles(c);
  return (
    <View style={{ flexDirection: "row", gap: space.sm, minWidth: 0 }}>
      <Text style={{ ...small(c), width: 96, flexShrink: 0 }}>{label}</Text>
      <Text
        selectable
        style={{
          color: r.foreground,
          fontSize: type.metadata.fontSize,
          lineHeight: type.metadata.lineHeight,
          flex: 1,
          minWidth: 0,
        }}
      >
        {value}
      </Text>
    </View>
  );
}

/** The one host status card: its name, its state, and where it connects now and next start. */
export function HostRow({ c, host }: { c: Colors; host: HostView }) {
  const r = roles(c);
  const { savedEndpoint } = host;
  const stateColor =
    host.state === "online" ? r.success : host.state === "offline" ? r.muted : r.warning;
  return (
    <View
      accessibilityLabel={`${host.label} host ${host.id}, ${STATE_TEXT[host.state]}`}
      style={{ ...sectionCard(c), gap: space.xs }}
    >
      <View style={{ flexDirection: "row", alignItems: "center", gap: space.xs, minWidth: 0 }}>
        <View
          style={{
            width: 8,
            height: 8,
            borderRadius: radius.control,
            backgroundColor: stateColor,
            flexShrink: 0,
          }}
        />
        <Text
          numberOfLines={1}
          style={{
            color: r.foreground,
            fontWeight: "600",
            fontSize: type.body.fontSize,
            lineHeight: type.body.lineHeight,
            flexShrink: 0,
          }}
        >
          {host.label}
        </Text>
        <View style={{ flex: 1 }} />
        <Text
          style={{
            color: stateColor,
            fontSize: type.metadata.fontSize,
            lineHeight: type.metadata.lineHeight,
            flexShrink: 0,
          }}
        >
          {STATE_TEXT[host.state]}
        </Text>
      </View>
      <Detail c={c} label="Endpoint" value={host.endpoint} />
      {savedEndpoint !== undefined && savedEndpoint !== host.endpoint && (
        <Detail c={c} label="Next start" value={savedEndpoint ?? "No saved override"} />
      )}
    </View>
  );
}

/** Settings → Hosts: the one host status card, with loading and error states. */
export function HostsPanel({
  c,
  list,
  loading,
  loadError,
  retry,
}: {
  c: Colors;
  list: HostList | undefined;
  loading: boolean;
  loadError: unknown;
  retry: () => void;
}) {
  return (
    <Section c={c} title="Hosts" last description="The host the Rust engine runs on.">
      {loadError ? (
        <View style={{ gap: space.xs }}>
          <Text
            accessibilityRole="alert"
            style={{
              color: roles(c).warning,
              fontSize: type.body.fontSize,
              lineHeight: type.body.lineHeight,
            }}
          >{`Couldn't read the host: ${errorText(loadError)}`}</Text>
          <View style={row}>
            <Button small c={c} text="Retry" label="Retry reading the host" onPress={retry} />
          </View>
        </View>
      ) : null}
      {!list && loading && (
        <Text accessibilityLiveRegion="polite" style={muted(c)}>
          Reading the host…
        </Text>
      )}
      {list && !list.hosts.length && (
        <Text style={muted(c)}>None yet. A host registers when it connects.</Text>
      )}
      {list?.hosts.map((host) => (
        <HostRow key={host.id} c={c} host={host} />
      ))}
    </Section>
  );
}
