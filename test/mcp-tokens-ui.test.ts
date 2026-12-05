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
