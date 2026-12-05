import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { mount, useNativeStubs } from "./support/render";
import { HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS, waitFor } from "./support/budgets";
import { formatLocalDateTime } from "../shared/date-time";
import type { McpToken } from "../shared/schema/mcp-tokens";

useNativeStubs();
const h = React.createElement;
const colors = new Proxy({}, { get: () => "#123" }) as never;
const settle = (probe: () => boolean) =>
  waitFor(probe, HOST_RUN_FIXTURE_EVENT_TIMEOUT_MS, "MCP tokens UI to settle");

test("McpTokensSettings lists active and revoked tokens, copies endpoint, creates once, and revokes", async (t) => {
  const { McpTokensSettings } = await import("../client/web/mcp-tokens");
  const createdMs = 1_800_000_000_000;
  const lastUsedMs = 1_800_003_600_000;
  const revokedMs = 1_800_007_200_000;
  let tokens: McpToken[] = [
    {
      id: "tok-active",
      name: "gemini-desktop",
      createdAtMs: createdMs,
      lastUsedAtMs: lastUsedMs,
      revokedAtMs: null,
    },
    {
      id: "tok-revoked",
      name: "old-cli",
      createdAtMs: createdMs - 60_000,
      lastUsedAtMs: null,
      revokedAtMs: revokedMs,
    },
  ];
  const calls: Array<{ url: string; method: string; body?: string }> = [];
  const copied: string[] = [];

  const fetcher = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    const method = init?.method ?? "GET";
    const body = typeof init?.body === "string" ? init.body : undefined;
    calls.push({ url, method, body });

    if (method === "GET" && url === "/api/engine/settings/mcp-tokens") {
      return Response.json(tokens);
    }
    if (method === "POST" && url === "/api/engine/settings/mcp-tokens") {
      const parsed = JSON.parse(body ?? "{}") as { name: string };
      if (tokens.some((entry) => entry.revokedAtMs === null && entry.name === parsed.name)) {
        return Response.json(
          { error: "an active MCP token already has this name" },
          { status: 409 },
        );
      }
      const created = {
        id: "tok-new",
        name: parsed.name,
        createdAtMs: createdMs + 10_000,
        lastUsedAtMs: null,
        revokedAtMs: null,
        token: "nmcp_" + "a".repeat(64),
      };
      const { token: _secret, ...meta } = created;
      tokens = [...tokens, meta];
      return Response.json(created);
    }
    if (
      method === "POST" &&
      url === "/api/engine/settings/mcp-tokens/tok-new/revoke"
    ) {
      let updated: McpToken | undefined;
      tokens = tokens.map((entry) => {
        if (entry.id === "tok-new") {
          updated = { ...entry, revokedAtMs: revokedMs + 5_000 };
          return updated;
        }
        return entry;
      });
      return Response.json(updated);
    }
    return new Response(JSON.stringify({ error: "unexpected route" }), {
      status: 404,
    });
  }) as typeof fetch;

  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(McpTokensSettings, {
        c: colors,
        inset: 16,
        fetcher,
        endpoint: "http://127.0.0.1:4319/mcp",
        copy: (value: string) => {
          copied.push(value);
          return true;
        },
      }),
    }),
  );
  t.after(() => ui.update(h("View")));

  await settle(() => ui.text().includes("gemini-desktop"));
  assert.equal(
    ui.get("MCP endpoint URL").children.join(""),
    "http://127.0.0.1:4319/mcp",
  );
  ui.press("Copy MCP endpoint URL");
  await settle(() => copied.includes("http://127.0.0.1:4319/mcp"));

  // Active and revoked metadata & formatted timestamps render accurately.
  assert.ok(ui.text().includes("Active"));
  assert.ok(ui.text().includes("Revoked"));
  assert.ok(
    ui.text().includes(formatLocalDateTime(new Date(createdMs).toISOString())),
  );
  assert.ok(
    ui.text().includes(formatLocalDateTime(new Date(lastUsedMs).toISOString())),
  );
  assert.ok(
    ui.text().includes(formatLocalDateTime(new Date(revokedMs).toISOString())),
  );
  assert.ok(ui.query("Revoke gemini-desktop"));
  assert.equal(ui.query("Revoke old-cli"), undefined);

  // Duplicate active name surfaces conflict cleanly.
  ui.type("Token name", "gemini-desktop");
  ui.press("Create token");
  await settle(() =>
    ui.text().includes("an active MCP token already has this name"),
  );

  // Creating a new token displays plaintext once with warning and copy support.
  ui.type("Token name", "workstation-stdio");
  ui.press("Create token");
  await settle(() => Boolean(ui.query("Plaintext MCP token")));
  const plaintext = ui.get("Plaintext MCP token").children.join("");
  assert.equal(plaintext, "nmcp_" + "a".repeat(64));
  assert.match(ui.text(), /shown once/i);
  ui.press("Copy MCP token");
  await settle(() => copied.includes(plaintext));
  assert.ok(ui.query("Revoke workstation-stdio"));

  // Revoking the newly created token refreshes state and clears the one-time secret card.
  ui.press("Revoke workstation-stdio");
  await settle(
    () =>
      !ui.query("Revoke workstation-stdio") &&
      !ui.query("Plaintext MCP token"),
  );
  assert.equal(
    calls.some(
      (call) =>
        call.method === "POST" &&
        call.url === "/api/engine/settings/mcp-tokens/tok-new/revoke",
    ),
    true,
  );
});

test("McpTokensSettings reconciles committed creates and revokes when responses are lost", async (t) => {
  const { McpTokensSettings } = await import("../client/web/mcp-tokens");
  const createdMs = 1_800_000_000_000;
  const revokedMs = 1_800_005_000_000;
  let tokens: McpToken[] = [];
  let createCalls = 0;
  let revokeCalls = 0;
  let failGet = false;
  let dropCreateResponse = false;
  let dropRevokeResponse = false;

  const fetcher = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    const method = init?.method ?? "GET";
    const body = typeof init?.body === "string" ? init.body : undefined;

    if (method === "GET" && url === "/api/engine/settings/mcp-tokens") {
      if (failGet) {
        throw new Error("socket hang up");
      }
      return Response.json(tokens);
    }
    if (method === "POST" && url === "/api/engine/settings/mcp-tokens") {
      createCalls += 1;
      const parsed = JSON.parse(body ?? "{}") as { name: string };
      const created = {
        id: `tok-${createCalls}`,
        name: parsed.name,
        createdAtMs: createdMs + createCalls * 1000,
        lastUsedAtMs: null,
        revokedAtMs: null,
        token: "nmcp_" + String(createCalls).repeat(64),
      };
      const { token: _secret, ...meta } = created;
      tokens = [...tokens, meta];
      if (dropCreateResponse) {
        throw new Error("network response lost");
      }
      return Response.json(created);
    }
    const revokeMatch = /^\/api\/engine\/settings\/mcp-tokens\/([^/]+)\/revoke$/.exec(url);
    if (method === "POST" && revokeMatch) {
      revokeCalls += 1;
      let updated: McpToken | undefined;
      tokens = tokens.map((entry) => {
        if (entry.id === revokeMatch[1]) {
          updated = { ...entry, revokedAtMs: revokedMs + revokeCalls * 1000 };
          return updated;
        }
        return entry;
      });
      if (dropRevokeResponse) {
        throw new Error("network response lost");
      }
      return Response.json(updated);
    }
    return new Response(JSON.stringify({ error: "unexpected route" }), {
      status: 404,
    });
  }) as typeof fetch;

  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(McpTokensSettings, {
        c: colors,
        inset: 16,
        fetcher,
        endpoint: "http://127.0.0.1:4319/mcp",
        copy: () => true,
      }),
    }),
  );
  t.after(() => ui.update(h("View")));

  await settle(() => ui.text().includes("No MCP tokens yet."));

  // 1. Committed create with lost response immediately reconciles metadata without retrying POST.
  dropCreateResponse = true;
  ui.type("Token name", "orphan-candidate");
  ui.press("Create token");
  await settle(() => Boolean(ui.query("Revoke orphan-candidate")));
  assert.equal(createCalls, 1, "must not retry unconfirmed POST create");
  assert.equal(ui.query("Plaintext MCP token"), undefined);
  assert.match(ui.text(), /one-time secret cannot be viewed/i);

  // 2. Unconfirmed create + failed GET keeps Retry refresh available even after editing name and copying endpoint.
  failGet = true;
  ui.type("Token name", "second-orphan");
  ui.press("Create token");
  await settle(() => Boolean(ui.query("Retry refresh MCP tokens")));
  assert.equal(createCalls, 2);
  ui.type("Token name", "edited-while-pending");
  ui.press("Copy MCP endpoint URL");
  await settle(() => ui.text().includes("Copied"));
  assert.ok(
    ui.query("Retry refresh MCP tokens"),
    "editing name or copying endpoint must keep Retry refresh available",
  );
  assert.equal(ui.get("Create token").props.accessibilityState.disabled, true);
  failGet = false;
  ui.press("Retry refresh MCP tokens");
  await settle(() => Boolean(ui.query("Revoke second-orphan")));
  assert.equal(createCalls, 2, "Retry refresh must not send another POST create");

  // 3. Committed revoke of a newly displayed token with lost response clears the secret and updates to Revoked.
  dropCreateResponse = false;
  ui.type("Token name", "displayed-token");
  ui.press("Create token");
  await settle(() => Boolean(ui.query("Plaintext MCP token")));
  dropRevokeResponse = true;
  ui.press("Revoke displayed-token");
  await settle(
    () =>
      !ui.query("Revoke displayed-token") &&
      !ui.query("Plaintext MCP token") &&
      ui.text().includes("confirms it is now revoked"),
  );
  assert.equal(revokeCalls, 1, "must not retry unconfirmed POST revoke");

  // 4. Committed revoke where both POST and GET fail hides stale secret and reconciles on Retry refresh.
  dropCreateResponse = false;
  dropRevokeResponse = false;
  ui.type("Token name", "fourth-token");
  ui.press("Create token");
  await settle(() => Boolean(ui.query("Plaintext MCP token")));
  dropRevokeResponse = true;
  failGet = true;
  ui.press("Revoke fourth-token");
  await settle(() => Boolean(ui.query("Retry refresh MCP tokens")));
  assert.equal(ui.query("Plaintext MCP token"), undefined);
  failGet = false;
  ui.press("Retry refresh MCP tokens");
  await settle(
    () =>
      !ui.query("Revoke fourth-token") &&
      ui.text().includes("confirms it is now revoked"),
  );
  assert.equal(revokeCalls, 2);
});

test("McpTokensSettings preserves uncertainty for pre-existing same-name tokens and delayed in-flight creates", async (t) => {
  const { McpTokensSettings } = await import("../client/web/mcp-tokens");
  const createdMs = 1_800_000_000_000;
  let tokens: McpToken[] = [
    {
      id: "tok-existing",
      name: "gemini-desktop",
      createdAtMs: createdMs,
      lastUsedAtMs: createdMs + 1000,
      revokedAtMs: null,
    },
  ];
  let postAttempts = 0;
  let mode: "fail-before-service" | "delayed-commit" = "fail-before-service";
  let delayedCommitReady = false;

  const fetcher = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    const method = init?.method ?? "GET";
    const body = typeof init?.body === "string" ? init.body : undefined;

    if (method === "GET" && url === "/api/engine/settings/mcp-tokens") {
      if (mode === "delayed-commit" && delayedCommitReady) {
        if (!tokens.some((entry) => entry.id === "tok-delayed")) {
          tokens = [
            ...tokens,
            {
              id: "tok-delayed",
              name: "delayed-client",
              createdAtMs: createdMs + 5000,
              lastUsedAtMs: null,
              revokedAtMs: null,
            },
          ];
        }
      }
      return Response.json(tokens);
    }
    if (method === "POST" && url === "/api/engine/settings/mcp-tokens") {
      postAttempts += 1;
      void body;
      throw new Error("network response lost");
    }
    return new Response(JSON.stringify({ error: "unexpected route" }), {
      status: 404,
    });
  }) as typeof fetch;

  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(McpTokensSettings, {
        c: colors,
        inset: 16,
        fetcher,
        endpoint: "http://127.0.0.1:4319/mcp",
        copy: () => true,
      }),
    }),
  );
  t.after(() => ui.update(h("View")));

  await settle(() => Boolean(ui.query("Revoke gemini-desktop")));

  // 1. Pre-existing active token with same name: never tell operator to revoke it as newly created.
  mode = "fail-before-service";
  ui.type("Token name", "gemini-desktop");
  ui.press("Create token");
  await settle(() => ui.text().includes("already existed before this request"));
  assert.equal(postAttempts, 1);
  assert.doesNotMatch(ui.text(), /Revoke "gemini-desktop" before creating/i);
  assert.ok(ui.query("Revoke gemini-desktop"));

  // 2. Write still in flight during initial refresh, then commits before second refresh.
  mode = "delayed-commit";
  ui.type("Token name", "delayed-client");
  ui.press("Create token");
  await settle(() => Boolean(ui.query("Retry refresh MCP tokens")));
  assert.equal(postAttempts, 2);
  assert.match(ui.text(), /in-flight write may still complete/i);
  assert.equal(ui.get("Create token").props.accessibilityState.disabled, true);

  delayedCommitReady = true;
  ui.press("Retry refresh MCP tokens");
  await settle(() => Boolean(ui.query("Revoke delayed-client")));
  assert.equal(postAttempts, 2, "must not send a second POST create");
  assert.match(ui.text(), /A new active token named "delayed-client" appeared/i);
  assert.equal(ui.query("Retry refresh MCP tokens"), undefined);
});
