import assert from "node:assert/strict";
/** Poll a condition every 25 ms until its deadline. */
export async function waitFor(check: () => boolean, timeoutMs = 120_000, message = "condition") {
  await settle(check, { timeoutMs, intervalMs: 25, label: `Timed out waiting for ${message}` });
}

/** Wait for a labelled node, then return it through the renderer's own lookup. */
export async function waitForLabel<T>(
  ui: { query(label: string | RegExp): T | undefined; get(label: string | RegExp): T },
  label: string | RegExp,
): Promise<T> {
  await settle(() => Boolean(ui.query(label)), {
    attempts: 400,
    intervalMs: 5,
    label: `Expected node ${label}`,
  });
  return ui.get(label);
}

export const tick = () =>
  new Promise<void>((resolve) => {
    setImmediate(resolve);
  });

type SettleOptions = {
  attempts?: number;
  timeoutMs?: number;
  intervalMs?: number | "immediate";
  label?: string;
};

/** Poll with the caller's existing attempt or deadline budget. */
export async function settle(
  probe: () => boolean,
  {
    attempts,
    timeoutMs = 3_000,
    intervalMs = 10,
    label = "screen did not settle",
  }: SettleOptions = {},
) {
  const deadline = Date.now() + timeoutMs;
  for (
    let attempt = 0;
    attempts === undefined ? Date.now() < deadline : attempt < attempts;
    attempt++
  ) {
    if (probe()) return;
    if (intervalMs === "immediate") await tick();
    else
      await new Promise<void>((resolve) => {
        setTimeout(resolve, intervalMs);
      });
  }
  assert.fail(label);
}

/** Bind a polling budget for tests with many assertions on the same surface. */
export function createSettler(options: SettleOptions, formatLabel = (label: string) => label) {
  return (probe: () => boolean, label?: string) =>
    settle(probe, { ...options, label: label === undefined ? options.label : formatLabel(label) });
}

export const basicTheme = {
  surface0: "#101010",
  surface1: "#181818",
  surface2: "#202020",
  border: "#333333",
  foreground: "#f0f0f0",
  foregroundMuted: "#9a9a9a",
  accent: "#4a90e2",
  accentForeground: "#ffffff",
  statusSuccess: "#4caf50",
  statusWarning: "#e0a800",
  statusDanger: "#d9534f",
} as const;

export const boardDark = {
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
} as const;

export const boardDarkFull = { ...boardDark, statusSuccess: "#3fb950" } as const;
export const settingsDark = { ...boardDarkFull, accentForeground: "#fff" } as const;

export const boardLight = {
  accent: "#0969da",
  accentForeground: "#ffffff",
  surface0: "#ffffff",
  surface1: "#f6f8fa",
  surface2: "#e8eaee",
  border: "#d0d7de",
  foreground: "#1f2328",
  foregroundMuted: "#59636e",
  statusWarning: "#9a6700",
  statusDanger: "#d1242f",
} as const;

export const themedMenu = {
  accent: "#346bf1",
  accentForeground: "#ffffff",
  surface0: "#000000",
  surface1: "#111111",
  surface2: "#111111",
  surfaceNavigation: "#0f0f0f",
  border: "#191919",
  foreground: "#f5f5f5",
  foregroundMuted: "#818181",
  statusSuccess: "#2aa56d",
  statusWarning: "#fe9a00",
  statusDanger: "#fb414a",
} as const;
