/**
 * The board's host boundary. Board components and shared code reach the host
 * through the shell in client/shell, never the Paseo plugin package, so the same
 * components run in the browser shell.
 */
import { test } from "node:test";
import assert from "node:assert/strict";

void test("shell injection preserves hook and component identities synchronously", async () => {
  const shell = await import("../client/shell");
  const first = {
    useRpc: () => () => Promise.resolve(undefined),
    useWorkspace: () => null,
    Icon: () => null,
  } as unknown as import("../client/shell").BoardShell;
  shell.bindBoardShell(first);
  assert.equal(shell.useRpc, first.useRpc);
  assert.equal(shell.useWorkspace, first.useWorkspace);
  assert.equal(shell.Icon, first.Icon);
  const second = { ...first, Icon: () => null };
  shell.bindBoardShell(second);
  assert.equal(shell.Icon, second.Icon);
});
