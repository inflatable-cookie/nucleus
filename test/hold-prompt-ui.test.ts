import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { readFileSync } from "node:fs";
import { createRustBoardTransport } from "../client/web/rust-board";
import { mount, useNativeStubs } from "./support/render";

useNativeStubs();

test("a Rust held task shows its state and opens the selected task", async () => {
  const raw: unknown = JSON.parse(
    readFileSync(new URL("./fixtures/rust-task-order-rows.json", import.meta.url), "utf8"),
  );
  const rows = await createRustBoardTransport(async () => Response.json(raw)).list(
    new AbortController().signal,
  );
  const held = rows.find((task) => task.identity.id === "captured-heldQueue");
  assert.ok(held);
  let selected: string | null = null;
  const { RustListRows } = await import("../client/board/inbox-list");
  const ui = mount(
    React.createElement(RustListRows, {
      c: new Proxy({}, { get: () => "#000" }) as never,
      view: "queue",
      column: "queue",
      rust: {
        tasks: [held],
        error: null,
        retry: () => {},
        selected: null,
        onSelect: (id) => {
          selected = id;
        },
        project: () => ({ name: "Fixture project", badge: null }),
      },
    }),
  );
  try {
    const row = ui.get("#3, Held queued task");
    assert.ok(row);
    assert.match(ui.text(), /Held queued task.*Queued/);
    assert.equal(held.hold?.reason, "Held for fixture");
    ui.press("#3, Held queued task");
    assert.equal(selected, held.identity.id);
  } finally {
    ui.update(React.createElement("View"));
  }
});
