/**
 * nucleus#1909: the date-time picker's minute choices are a segmented control,
 * so they take the same soft-pill surfaces as the other Board and Settings
 * controls instead of the accent-filled small button.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { mount, useNativeStubs } from "./support/render";

useNativeStubs();
const h = React.createElement;
const theme = {
  accent: "#4a90e2",
  accentForeground: "#ffffff",
  surface0: "#101010",
  surface1: "#181818",
  surface2: "#202020",
  border: "#333333",
  foreground: "#f0f0f0",
  foregroundMuted: "#9a9a9a",
  statusSuccess: "#4caf50",
  statusWarning: "#e0a800",
  statusDanger: "#d9534f",
} as const;
const c = theme as never;
/** The soft pill: a foreground wash at the `pillWash` step. */
const pill = (alpha: number) => `rgba(240, 240, 240, ${alpha})`;

test("the minute segments are soft pills at rest, hover and selection", async () => {
  const { DateTimeField } = await import("../client/date-time-field");
  // The fresh pick starts at the next whole hour, so :00 is the selected minute.
  const now = () => new Date(2026, 11, 20, 9, 10).getTime();
  const ui = mount(
    h(DateTimeField, {
      c,
      label: "Revisit",
      value: null,
      onChange: () => {},
      now,
    }),
  );
  ui.press("Revisit: Not set");
  const minute = (value: string) => ui.get(`Minute ${value}`);
  assert.equal(minute("00").props.style.borderWidth, undefined, "no border");
  assert.equal(
    minute("00").props.style.backgroundColor,
    pill(0.145),
    "the draft's minute takes the selected pill",
  );
  assert.equal(
    minute("15").props.style.backgroundColor,
    pill(0.045),
    "the other minutes rest",
  );
  minute("15").props.onHoverIn();
  assert.equal(
    minute("15").props.style.backgroundColor,
    pill(0.08),
    "hover steps the pill up",
  );
  minute("15").props.onHoverOut();
  assert.equal(minute("15").props.style.backgroundColor, pill(0.045));
  ui.press("Minute 15");
  assert.equal(
    ui.get("Minute 15").props.style.backgroundColor,
    pill(0.145),
    "choosing a minute moves the selected pill",
  );
  assert.equal(
    ui.get("Minute 00").props.style.backgroundColor,
    pill(0.045),
    "the previous minute returns to rest",
  );
});
