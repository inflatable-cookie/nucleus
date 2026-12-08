import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { mount, useNativeStubs, type HostNode } from "./support/render";

useNativeStubs();
const h = React.createElement;
const colors = {
  accent: "#346cf1",
  accentForeground: "#ffffff",
  surface0: "#000000",
  surface1: "#111111",
  surface2: "#1c1c1c",
  border: "#3a3a3a",
  foreground: "#f5f5f5",
  foregroundMuted: "#818181",
  statusSuccess: "#19bc7d",
  statusWarning: "#e8a33d",
  statusDanger: "#ef5b5b",
} as never;
/** The soft pill: a foreground wash at the `pillWash` step (nucleus#1909). */
const pill = (alpha: number) => `rgba(245, 245, 245, ${alpha})`;

test("queue actions lead a viewport-constrained scrolling menu", async () => {
  const { BoardHeader } = await import("../client/board/header");
  const state = {
    connected: true,
    paused: false,
    dispatchHeld: false,
    drained: false,
    projectLimitOverrides: {},
    projectCapacities: [],
  };
  const query = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const ui = mount(
    h(QueryClientProvider, {
      client: query,
      children: h(PluginRpcProvider, {
        invoke: async () => ({}),
        children: h(BoardHeader, {
          c: colors,
          state: state as never,
          refetchState: async () => {},
          busy: false,
          act: async () => {},
          error: "",
          onDismissError: () => {},
          readError: null,
          staleRead: null,
          inset: 12,
          settingsOpener: null,
          filter: null,
          children: null,
        }),
      }),
    }),
  );
  const pause = ui.get("Pause and drain");
  assert.equal(pause.props.accessibilityHint, "Pause and drain");
  assert.equal(pause.props.style.borderTopRightRadius, 0);
  assert.equal(pause.props.style.borderBottomRightRadius, 0);
  assert.equal(
    pause.props.style.backgroundColor,
    pill(0.045),
    "the pause button rests as a soft pill",
  );
  assert.doesNotMatch(ui.text(), /Pause and drain/, "the button displays only its icon");
  pause.props.onHoverIn();
  assert.match(ui.text(), /Pause and drain/, "hover reveals the icon button label");
  assert.equal(
    ui.get("Pause and drain").props.style.backgroundColor,
    pill(0.08),
    "hover steps the pill up",
  );
  ui.get("Pause and drain").props.onHoverOut();
  assert.doesNotMatch(ui.text(), /Pause and drain/, "leaving the button hides the label");
  const chevron = () => ui.get("Queue controls menu");
  assert.equal(
    chevron().props.style.borderLeftWidth,
    undefined,
    "no divider between the joined halves",
  );
  assert.equal(
    chevron().props.style.backgroundColor,
    pill(0.045),
    "the chevron rests as the same pill",
  );
  chevron().props.onHoverIn();
  assert.equal(
    chevron().props.style.backgroundColor,
    pill(0.08),
    "the chevron hovers as the same pill",
  );
  chevron().props.onHoverOut();
  chevron().props.onFocus();
  assert.ok(
    ui
      .ofType("View")
      .find((node) => node.props.pointerEvents === "none" && node.props.style?.borderWidth === 2),
    "keyboard focus draws the chevron ring",
  );
  chevron().props.onBlur();
  ui.press("Queue controls menu");
  assert.equal(
    chevron().props.style.backgroundColor,
    pill(0.145),
    "an open menu keeps the selected pill",
  );
  const menu = ui.get("Queue controls");
  const children = menu.children.filter((node): node is HostNode => typeof node !== "string");
  assert.deepEqual(
    children.slice(0, 3).map((node) => node.props.accessibilityLabel),
    ["Pause", "Dispatch hold", "Stop"],
  );
  assert.equal(
    ui.query(/^Project slot usage/),
    undefined,
    "the slot table is retired on the Rust board",
  );
  assert.equal(menu.type, "ScrollView");
  assert.equal(menu.props.nestedScrollEnabled, true);
  assert.ok(menu.props.style.maxHeight > 0 && menu.props.style.maxHeight < 900);
  ui.update(h("View"));
  query.clear();
});
