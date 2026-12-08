import { z } from "zod";

/**
 * The task lifecycle phase. The engine owns the stored values; this is the one
 * declaration the board rows and the project-management inventory validate
 * against, and `shared/task-state.ts` presents it.
 */
export const taskPhaseSchema = z.enum([
  "queued",
  "dispatching",
  "working",
  "awaiting_review",
  "report_ready",
  "blocked",
  "error",
  "needs_attention",
  "cancelled",
  "reviewing",
  "changes_requested",
  "verifying",
  "merging",
  "syncing",
  "closing",
  "done",
]);

export type TaskPhase = z.infer<typeof taskPhaseSchema>;
