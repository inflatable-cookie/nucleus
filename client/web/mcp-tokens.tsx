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
  | {
      kind: "create";
      name: string;
      detail: string;
      knownIdsBefore: ReadonlySet<string> | null;
      status: "refresh-failed" | "uncertain-absent";
      readError?: string;
    }
  | {
      kind: "revoke";
      tokenId: string;
      tokenName: string;
      detail: string;
      readError: string;
    };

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

function reconcilePrompt(pending: PendingReconcile): string {
  if (pending.kind === "create") {
    if (pending.status === "uncertain-absent") {
      return `Creation of "${pending.name}" was not confirmed (${pending.detail}). Refreshed token metadata does not currently show a new active token with that name, though an in-flight write may still complete. Refresh again before retrying or dismiss to continue.`;
    }
    return `Could not confirm whether "${pending.name}" was created (${pending.detail}), and refreshing token metadata failed (${pending.readError ?? "unknown error"}). Refresh token metadata before retrying so you do not create an unshown orphan.`;
  }
  return `Could not confirm revocation for "${pending.tokenName}" (${pending.detail}), and refreshing token metadata failed (${pending.readError}). Refresh token metadata to inspect its status.`;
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
  ): { nextPending: PendingReconcile | null; notice: Notice } {
    if (pending.kind === "create") {
      const matchingActive = fresh.find(
        (entry) => entry.revokedAtMs === null && entry.name === pending.name,
      );
      if (matchingActive) {
        if (pending.knownIdsBefore === null) {
          return {
            nextPending: null,
            notice: {
              tone: "warning",
              text: `Creation of "${pending.name}" was not confirmed (${pending.detail}). An active token named "${pending.name}" is listed below, but prior token metadata was unavailable so it may be pre-existing; inspect it before taking action.`,
            },
          };
        }
        if (pending.knownIdsBefore.has(matchingActive.id)) {
          return {
            nextPending: null,
            notice: {
              tone: "warning",
              text: `An active token named "${pending.name}" already existed before this request, and creation was not confirmed (${pending.detail}). The existing token was left untouched.`,
            },
          };
        }
        setName("");
        return {
          nextPending: null,
          notice: {
            tone: "warning",
            text: `A new active token named "${pending.name}" appeared after the unconfirmed create, so its one-time secret cannot be viewed. Inspect it below or revoke it if you need a new secret.`,
          },
        };
      }
      return {
        nextPending: { ...pending, status: "uncertain-absent", readError: undefined },
        notice: {
          tone: "warning",
          text: `Creation of "${pending.name}" remains unconfirmed (${pending.detail}).`,
        },
      };
    }

    const current = fresh.find((entry) => entry.id === pending.tokenId);
    if (!current || current.revokedAtMs !== null) {
      if (createdToken?.id === pending.tokenId) {
        setCreatedToken(null);
      }
      return {
        nextPending: null,
        notice: {
          tone: "warning",
          text: `Revocation for "${pending.tokenName}" was unconfirmed, and refreshed token metadata confirms it is now revoked.`,
        },
      };
    }
    return {
      nextPending: null,
      notice: {
        tone: "warning",
        text: `Revocation for "${pending.tokenName}" was not confirmed (${pending.detail}). Refreshed metadata still shows it active (an in-flight revoke may still finish); refresh again or try revoking again.`,
      },
    };
  }

  async function reconcileWrite(pending: PendingReconcile) {
    try {
      const result = await tokensQuery.refetch({ throwOnError: true });
      const fresh = result.data ?? [];
      const settled = settlePending(pending, fresh);
      setPendingReconcile(settled.nextPending);
      setNotice(settled.nextPending ? null : settled.notice);
    } catch (readFailure) {
      if (
        pending.kind === "revoke" &&
        createdToken?.id === pending.tokenId
      ) {
        // Never keep a potentially-revoked plaintext secret displayed as active.
        setCreatedToken(null);
      }
      const message = errorText(readFailure);
      setPendingReconcile(
        pending.kind === "create"
          ? { ...pending, status: "refresh-failed", readError: message }
          : { ...pending, readError: message },
      );
      setNotice(null);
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
    const knownIdsBefore =
      tokensQuery.isSuccess && Array.isArray(tokensQuery.data)
        ? new Set(tokensQuery.data.map((entry) => entry.id))
        : null;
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
          knownIdsBefore,
          status: "refresh-failed",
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
          readError: "",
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

        {pendingReconcile && (
          <View
            accessibilityLabel="MCP token reconciliation"
            style={{
              gap: space.xs,
              padding: space.md,
              borderRadius: radius.card,
              backgroundColor: toneWash(r.warning, r.section),
            }}
          >
            <Text accessibilityRole="alert" style={{ color: r.warning }}>
              {reconcilePrompt(pendingReconcile)}
            </Text>
            <View style={row}>
              <Button
                small
                c={c}
                text="Retry refresh"
                label="Retry refresh MCP tokens"
                disabled={busy}
                onPress={() => void retryRefresh()}
              />
              {pendingReconcile.kind === "create" &&
                pendingReconcile.status === "uncertain-absent" && (
                  <Button
                    small
                    c={c}
                    text="Dismiss"
                    label="Dismiss unconfirmed create"
                    disabled={busy}
                    onPress={() => setPendingReconcile(null)}
                  />
                )}
            </View>
          </View>
        )}

        {notice && (
          <Text
            accessibilityRole="alert"
            style={{
              color: notice.tone === "warning" ? r.warning : r.danger,
              flexShrink: 1,
            }}
          >
            {notice.text}
          </Text>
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
