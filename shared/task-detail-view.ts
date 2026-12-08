/**
 * Types shared with the Rust task dialog's progress strip (`client/task/progress-strip.tsx`).
 * The Rust task dialog reads Rust task and `next` rows directly.
 */

export type DetailTone = "danger" | "warning" | "accent" | "success" | "muted";

export type ProgressStep = {
  key: "queued" | "working" | "review" | "merge" | "close";
  label: string;
  sub: string;
  state: "done" | "current" | "todo";
  tone: DetailTone;
};
