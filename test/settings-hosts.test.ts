import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { mount, useNativeStubs } from "./support/render";
import { hostList } from "../shared/board-contracts";

useNativeStubs();
const h = React.createElement;
const hosts = () => import("../client/hosts-settings");

const dark = {
  accent: "#1f6feb",
  accentForeground: "#ffffff",
  surface0: "#0d1117",
  surface1: "#161b22",
  surface2: "#30363d",
  border: "#30363d",
  foreground: "#f0f6fc",
  foregroundMuted: "#8b949e",
  statusWarning: "#f0883e",
  statusDanger: "#f85149",
  statusSuccess: "#3fb950",
} as const;
const c = dark as never;

/** A `host.list` answer on the current wire shape, parsed through the contract. */
function hostListWith(savedEndpoint: string | null) {
  return hostList.output.parse({
    hosts: [
      {
        id: "t3",
        label: "T3 Code",
        endpoint: "http://127.0.0.1:3773/",
        savedEndpoint,
        state: "online",
      },
    ],
  });
}
const LIST = hostListWith("http://127.0.0.1:3773/");

async function mountHosts(overrides: Record<string, unknown> = {}) {
  const { HostsPanel } = await hosts();
  const invoke = async () => ({});
  const renderPanel = (props: Record<string, unknown>) => h(HostsPanel as never, props as never);
  const props: Record<string, unknown> = {
    c,
    list: LIST,
    loading: false,
    loadError: null,
    retry: () => {},
    ...overrides,
  };
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const tree = () =>
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke,
        children: h((props) => props.children, {
          children: renderPanel(props),
        }),
      }),
    });
  const ui = mount(tree());
  return {
    ui,
    update: (next: Record<string, unknown>) => {
      Object.assign(props, next);
      ui.update(tree());
    },
    done: () => {
      ui.update(h("View", null));
      client.clear();
    },
  };
}

test("the host status card shows the label, its state and its endpoint, including next start", async () => {
  // A saved endpoint equal to the running one adds no Next start row.
  const equal = await mountHosts({ list: hostListWith("http://127.0.0.1:3773/") });
  try {
    assert.ok(equal.ui.get("T3 Code host t3, Online"));
    assert.match(equal.ui.text(), /T3 Code/);
    assert.match(equal.ui.text(), /Online/);
    assert.match(equal.ui.text(), /Endpoint/);
    assert.match(equal.ui.text(), /127\.0\.0\.1:3773/);
    assert.doesNotMatch(equal.ui.text(), /Next start/);
    assert.doesNotMatch(equal.ui.text(), /Remove|Default host|Heartbeat|Show details/);
  } finally {
    equal.done();
  }
  // A differing saved endpoint shows as Next start beside the running endpoint.
  const staged = await mountHosts({ list: hostListWith("http://127.0.0.1:4100/") });
  try {
    assert.match(staged.ui.text(), /Endpoint/);
    assert.match(staged.ui.text(), /127\.0\.0\.1:3773/, "the running endpoint stays on the card");
    assert.match(staged.ui.text(), /Next start/);
    assert.match(
      staged.ui.text(),
      /127\.0\.0\.1:4100/,
      "the saved endpoint is the next-start value",
    );
  } finally {
    staged.done();
  }
  // No saved override says so as Next start beside the running endpoint.
  const none = await mountHosts({ list: hostListWith(null) });
  try {
    assert.match(none.ui.text(), /127\.0\.0\.1:3773/, "the running endpoint stays on the card");
    assert.match(none.ui.text(), /Next start/);
    assert.match(none.ui.text(), /No saved override/);
  } finally {
    none.done();
  }
});

test("an offline host reads Offline on the same card", async () => {
  const offline = hostList.output.parse({
    hosts: [{ id: "t3", label: "T3 Code", endpoint: "http://127.0.0.1:3773/", state: "offline" }],
  });
  const { ui, done } = await mountHosts({ list: offline });
  try {
    assert.ok(ui.get("T3 Code host t3, Offline"));
    assert.doesNotMatch(ui.text(), /Online/);
  } finally {
    done();
  }
});

test("an empty catalogue and a failed read each say so, and retry works", async () => {
  const empty = await mountHosts({ list: { hosts: [] } });
  try {
    assert.match(empty.ui.text(), /None yet/);
  } finally {
    empty.done();
  }
  let retried = 0;
  const failed = await mountHosts({
    list: undefined,
    loadError: new Error("service unavailable"),
    retry: () => {
      retried++;
    },
  });
  try {
    assert.match(failed.ui.text(), /Couldn't read the host: service unavailable/);
    failed.ui.press("Retry reading the host");
    assert.equal(retried, 1);
  } finally {
    failed.done();
  }
});

test("a pending read says it is reading the host", async () => {
  const { ui, done } = await mountHosts({ list: undefined, loading: true });
  try {
    assert.match(ui.text(), /Reading the host/);
  } finally {
    done();
  }
});
