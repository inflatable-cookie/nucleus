import React, { useMemo, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ScrollView, Text, View } from "react-native";
import {
  Button,
  Field,
  LabelHelp,
  Section,
  muted,
  row,
  sectionCard,
  type Colors,
} from "../controls";
import { radius, roles, space, toneWash, type as typeScale } from "../design";
import { errorText } from "../error-text";
import { formatLocalDateTime } from "../../shared/date-time";
import type { CreatedMcpToken, McpToken } from "../../shared/schema/mcp-tokens";
import { createRustApi } from "./rust-api";
import { isRustRefusal } from "./rust-board";

export const MCP_TOKENS_KEY = ["nucleus", "mcp-tokens"] as const;

type PendingReconcile =
  | { kind: "create"; name: string; detail: string }
  | { kind: "revoke"; tokenId: string; tokenName: string; detail: string };

type Notice = { text: string; tone: "danger" | "warning" };

export function defaultMcpEndpoint(): string {
  const origin =
    typeof window !== "undefined" ? window.location?.origin : undefined;
  if (origin && origin !== "null") return `${origin}/mcp`;
  return "http://127.0.0.1:4319/mcp";
}

async function copyToClipboard(value: string): Promise<boolean> {
  try {
    if (
      typeof navigator !== "undefined" &&
      typeof navigator.clipboard?.writeText === "function"
    ) {
      await navigator.clipboard.writeText(value);
      return true;
    }
  } catch {
    // Fall through to execCommand fallback.
  }
  try {
    if (
      typeof document !== "undefined" &&
      typeof document.execCommand === "function"
    ) {
      const textarea = document.createElement("textarea");
      textarea.value = value;
      textarea.setAttribute("readonly", "");
      textarea.style.position = "fixed";
      textarea.style.opacity = "0";
      document.body.appendChild(textarea);
      textarea.select();
      const copied = document.execCommand("copy");
      document.body.removeChild(textarea);
      return copied;
    }
  } catch {
    return false;
  }
  return false;
}

function formatTimestamp(ms: number): string {
  return formatLocalDateTime(new Date(ms).toISOString());
}

export function McpTokensSettings({
  c,
  inset,
  fetcher = fetch,
  endpoint,
  copy = copyToClipboard,
}: {
  c: Colors;
  inset: number;
  fetcher?: typeof fetch;
  endpoint?: string;
  copy?: (value: string) => Promise<boolean> | boolean;
}) {
  const r = roles(c);
  const queryClient = useQueryClient();
  const api = useMemo(() => createRustApi(fetcher), [fetcher]);
  const mcpEndpoint = endpoint ?? defaultMcpEndpoint();

  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const [revokingId, setRevokingId] = useState<string | null>(null);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [pendingReconcile, setPendingReconcile] =
    useState<PendingReconcile | null>(null);
  const [createdToken, setCreatedToken] = useState<CreatedMcpToken | null>(null);
  const [copiedTarget, setCopiedTarget] = useState<"endpoint" | "token" | null>(
    null,
  );

  const tokensQuery = useQuery({
    queryKey: MCP_TOKENS_KEY,
    queryFn: () => api.mcpTokens(),
    refetchOnMount: "always",
    retry: false,
  });

  function settlePending(
    pending: PendingReconcile,
    fresh: McpToken[],
  ): Notice {
    if (pending.kind === "create") {
      const committed = fresh.find(
        (entry) => entry.revokedAtMs === null && entry.name === pending.name,
      );
      if (committed) {
        setName("");
        return {
          tone: "warning",
          text: `Token "${pending.name}" was created, but its response was lost so its one-time secret cannot be shown. Revoke "${pending.name}" before creating a replacement.`,
        };
      }
      return {
        tone: "warning",
        text: `Token creation was unconfirmed (${pending.detail}). Refreshed token metadata shows "${pending.name}" is not active.`,
      };
    }
    const current = fresh.find((entry) => entry.id === pending.tokenId);
    if (!current || current.revokedAtMs !== null) {
      if (createdToken?.id === pending.tokenId) {
        setCreatedToken(null);
      }
      return {
        tone: "warning",
        text: `Revocation for "${pending.tokenName}" was unconfirmed, and refreshed token metadata confirms it is now revoked.`,
      };
    }
    return {
      tone: "warning",
      text: `Could not confirm revocation for "${pending.tokenName}" (${pending.detail}). Refreshed metadata shows it is still active; you can revoke it again.`,
    };
  }

  async function reconcileWrite(pending: PendingReconcile) {
    try {
      const result = await tokensQuery.refetch({ throwOnError: true });
      const fresh = result.data ?? [];
      setPendingReconcile(null);
      setNotice(settlePending(pending, fresh));
    } catch (readFailure) {
      if (
        pending.kind === "revoke" &&
        createdToken?.id === pending.tokenId
      ) {
        // Never keep a potentially-revoked plaintext secret displayed as active.
        setCreatedToken(null);
      }
      setPendingReconcile(pending);
      setNotice({
        tone: "warning",
        text:
          pending.kind === "create"
            ? `Could not confirm whether "${pending.name}" was created (${pending.detail}), and refreshing token metadata failed (${errorText(readFailure)}). Refresh token metadata before retrying so you do not create an unshown orphan.`
            : `Could not confirm revocation for "${pending.tokenName}" (${pending.detail}), and refreshing token metadata failed (${errorText(readFailure)}). Refresh token metadata to inspect its status.`,
      });
    }
  }

  async function retryRefresh() {
    if (busy || !pendingReconcile) return;
    setBusy(true);
    try {
      await reconcileWrite(pendingReconcile);
    } finally {
      setBusy(false);
    }
  }

  async function handleCopy(target: "endpoint" | "token", value: string) {
    const ok = await copy(value);
    if (!ok) {
      setNotice({ tone: "danger", text: "Could not copy to clipboard." });
      return;
    }
    setNotice(null);
    setCopiedTarget(target);
  }

  async function createToken() {
    const trimmed = name.trim();
    if (!trimmed || busy || pendingReconcile?.kind === "create") return;
    setBusy(true);
    setNotice(null);
    setCopiedTarget(null);
    try {
      const created = await api.createMcpToken(trimmed);
      setName("");
      setPendingReconcile(null);
      setCreatedToken(created);
      const { token: _secret, ...metadata } = created;
      queryClient.setQueryData<McpToken[]>(MCP_TOKENS_KEY, (prev) => [
        metadata,
        ...(prev ?? []).filter((entry) => entry.id !== metadata.id),
      ]);
      void tokensQuery.refetch().catch(() => undefined);
    } catch (failure) {
      if (isRustRefusal(failure)) {
        setNotice({ tone: "danger", text: errorText(failure) });
      } else {
        await reconcileWrite({
          kind: "create",
          name: trimmed,
          detail: errorText(failure),
        });
      }
    } finally {
      setBusy(false);
    }
  }

  async function revokeToken(token: McpToken) {
    if (busy || token.revokedAtMs !== null) return;
    setBusy(true);
    setRevokingId(token.id);
    setNotice(null);
    try {
      const revoked = await api.revokeMcpToken(token.id);
      setPendingReconcile(null);
      if (createdToken?.id === token.id) {
        setCreatedToken(null);
      }
      queryClient.setQueryData<McpToken[]>(MCP_TOKENS_KEY, (prev) =>
        (prev ?? []).map((entry) => (entry.id === revoked.id ? revoked : entry)),
      );
      void tokensQuery.refetch().catch(() => undefined);
    } catch (failure) {
      if (isRustRefusal(failure)) {
        setNotice({ tone: "danger", text: errorText(failure) });
        void tokensQuery.refetch().catch(() => undefined);
      } else {
        await reconcileWrite({
          kind: "revoke",
          tokenId: token.id,
          tokenName: token.name,
          detail: errorText(failure),
        });
      }
    } finally {
      setRevokingId(null);
      setBusy(false);
    }
  }

  const tokens = useMemo(() => {
    const list = tokensQuery.data ?? [];
    const active = list
      .filter((entry) => entry.revokedAtMs === null)
      .sort((a, b) => b.createdAtMs - a.createdAtMs);
    const revoked = list
      .filter((entry) => entry.revokedAtMs !== null)
      .sort((a, b) => (b.revokedAtMs ?? b.createdAtMs) - (a.revokedAtMs ?? a.createdAtMs));
    return [...active, ...revoked];
  }, [tokensQuery.data]);

  const createBlocked =
    busy || !name.trim() || pendingReconcile?.kind === "create";

  return (
    <ScrollView
      accessibilityLabel="MCP tokens settings"
      style={{ flex: 1, minHeight: 0 }}
      contentContainerStyle={{ gap: space.sm, paddingBottom: inset }}
    >
      <LabelHelp
        c={c}
        label="MCP Clients"
        text="Connect external MCP clients such as Gemini desktop to the loopback /mcp endpoint with a named bearer token, or run nucleus mcp for stdio clients. Tokens identify the client in task origins and audits."
      />

      <View
        accessibilityLabel="MCP endpoint card"
        style={{ ...sectionCard(c), gap: space.xs }}
      >
        <Text
          style={{
            ...muted(c),
            fontSize: typeScale.metadata.fontSize,
            lineHeight: typeScale.metadata.lineHeight,
          }}
        >
          Streamable HTTP endpoint
        </Text>
        <View style={{ ...row, justifyContent: "space-between" }}>
          <Text
            selectable
            accessibilityLabel="MCP endpoint URL"
            style={{
              color: r.foreground,
              fontFamily: "monospace",
              fontSize: typeScale.body.fontSize,
              lineHeight: typeScale.body.lineHeight,
              flexShrink: 1,
            }}
          >
            {mcpEndpoint}
          </Text>
          <Button
            small
            c={c}
            text={copiedTarget === "endpoint" ? "Copied" : "Copy"}
            label="Copy MCP endpoint URL"
            onPress={() => void handleCopy("endpoint", mcpEndpoint)}
          />
        </View>
      </View>

      <Section c={c} title="Create token" label="Create MCP token section">
        <View style={{ ...row, alignItems: "flex-end", flexWrap: "nowrap" }}>
          <View style={{ flex: 1, minWidth: 0 }}>
            <Field
              c={c}
              label="Token name"
              hideLabel
              placeholder="e.g. gemini-desktop"
              value={name}
              onChange={(next) => {
                setName(next);
                if (notice) setNotice(null);
              }}
              disabled={busy}
              invalid={notice?.tone === "danger"}
            />
          </View>
          <Button
            c={c}
            text="Create token"
            matchField
            disabled={createBlocked}
            onPress={() => void createToken()}
          />
        </View>

        {createdToken && (
          <View
            accessibilityLabel="Created MCP token"
            style={{
              gap: space.xs,
              padding: space.md,
              borderRadius: radius.card,
              backgroundColor: toneWash(r.warning, r.section),
            }}
          >
            <View style={{ ...row, justifyContent: "space-between" }}>
              <Text
                style={{
                  color: r.foreground,
                  fontWeight: "600",
                  fontSize: typeScale.body.fontSize,
                  lineHeight: typeScale.body.lineHeight,
                }}
              >
                {createdToken.name}
              </Text>
              <Button
                small
                c={c}
                text="Dismiss"
                label="Dismiss created token"
                onPress={() => setCreatedToken(null)}
              />
            </View>
            <Text
              accessibilityRole="alert"
              style={{
                color: r.warning,
                fontSize: typeScale.metadata.fontSize,
                lineHeight: typeScale.metadata.lineHeight,
              }}
            >
              Copy this token now. It is shown once and cannot be viewed again.
            </Text>
            <View style={{ ...row, justifyContent: "space-between" }}>
              <Text
                selectable
                accessibilityLabel="Plaintext MCP token"
                style={{
                  color: r.foreground,
                  fontFamily: "monospace",
                  fontSize: typeScale.metadata.fontSize,
                  lineHeight: typeScale.metadata.lineHeight,
                  flex: 1,
                  flexShrink: 1,
                }}
              >
                {createdToken.token}
              </Text>
              <Button
                small
                c={c}
                text={copiedTarget === "token" ? "Copied" : "Copy"}
                label="Copy MCP token"
                onPress={() => void handleCopy("token", createdToken.token)}
              />
            </View>
          </View>
        )}

        {notice && (
          <View style={row}>
            <Text
              accessibilityRole="alert"
              style={{
                color: notice.tone === "warning" ? r.warning : r.danger,
                flex: 1,
                flexShrink: 1,
              }}
            >
              {notice.text}
            </Text>
            {pendingReconcile && (
              <Button
                small
                c={c}
                text="Retry refresh"
                label="Retry refresh MCP tokens"
                disabled={busy}
                onPress={() => void retryRefresh()}
              />
            )}
          </View>
        )}
      </Section>

      <Section c={c} title="Tokens" label="Named MCP tokens section" last>
        {tokensQuery.isPending && (
          <Text accessibilityRole="text" style={muted(c)}>
            Loading MCP tokens…
          </Text>
        )}
        {tokensQuery.isError && !pendingReconcile && (
          <View style={row}>
            <Text accessibilityRole="alert" style={{ color: r.danger, flexShrink: 1 }}>
              {errorText(tokensQuery.error)}
            </Text>
            <Button
              c={c}
              text="Retry"
              label="Retry MCP tokens"
              onPress={() => void tokensQuery.refetch()}
            />
          </View>
        )}
        {tokensQuery.isSuccess && tokens.length === 0 && (
          <Text style={muted(c)}>No MCP tokens yet.</Text>
        )}
        {tokensQuery.isSuccess &&
          tokens.map((token) => {
            const revoked = token.revokedAtMs !== null;
            const lastUsed =
              token.lastUsedAtMs !== null
                ? `Last used ${formatTimestamp(token.lastUsedAtMs)}`
                : "Never used";
            return (
              <View
                key={token.id}
                accessibilityLabel={`MCP token ${token.name}`}
                style={{ ...sectionCard(c), gap: space.xxs }}
              >
                <View style={{ ...row, justifyContent: "space-between" }}>
                  <View style={{ ...row, flexShrink: 1 }}>
                    <Text
                      style={{
                        color: revoked ? r.muted : r.foreground,
                        fontWeight: "600",
                        fontSize: typeScale.body.fontSize,
                        lineHeight: typeScale.body.lineHeight,
                      }}
                    >
                      {token.name}
                    </Text>
                    <Text
                      style={{
                        color: revoked ? r.muted : r.success,
                        fontSize: typeScale.metadata.fontSize,
                        lineHeight: typeScale.metadata.lineHeight,
                      }}
                    >
                      {revoked ? "Revoked" : "Active"}
                    </Text>
                  </View>
                  {!revoked && (
                    <Button
                      small
                      c={c}
                      text={revokingId === token.id ? "Revoking…" : "Revoke"}
                      label={`Revoke ${token.name}`}
                      disabled={busy}
                      onPress={() => void revokeToken(token)}
                    />
                  )}
                </View>
                <Text
                  style={{
                    ...muted(c),
                    fontSize: typeScale.metadata.fontSize,
                    lineHeight: typeScale.metadata.lineHeight,
                  }}
                >
                  {`Created ${formatTimestamp(token.createdAtMs)} · ${lastUsed}`}
                  {token.revokedAtMs !== null
                    ? ` · Revoked ${formatTimestamp(token.revokedAtMs)}`
                    : ""}
                </Text>
              </View>
            );
          })}
      </Section>
    </ScrollView>
  );
}
