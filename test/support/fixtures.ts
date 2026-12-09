import assert from "node:assert/strict";
export { waitFor } from "./budgets";

export const tick = () =>
  new Promise<void>((resolve) => {
    setImmediate(resolve);
  });

export async function settle(probe: () => boolean, label = "screen") {
  for (const deadline = Date.now() + 3_000; Date.now() < deadline;) {
    if (probe()) return;
    await new Promise((resolve) => {
      setTimeout(resolve, 10);
    });
  }
  assert.fail(`${label} did not settle`);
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

export const boardDarkFull = {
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

export const settingsDark = {
  accent: "#1f6feb",
  accentForeground: "#fff",
  surface0: "#0d1117",
  surface1: "#161b22",
  surface2: "#30363d",
  border: "#30363d",
  foreground: "#f0f6fc",
  foregroundMuted: "#8b949e",
  statusSuccess: "#3fb950",
  statusWarning: "#f0883e",
  statusDanger: "#f85149",
} as const;
