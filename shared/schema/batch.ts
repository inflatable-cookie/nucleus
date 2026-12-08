import { z } from "zod";

const count = z.number().int().nonnegative();
const head = z.string().regex(/^[a-f0-9]{40}$/);

/** Durable item-state counts shared by batch summaries and shard rows. */
export const batchItemCountsSchema = z.object({
  pending: count,
  leased: count,
  done: count,
  approved: count,
  failed: count,
  skipped: count,
});

/** Durable shard state counts shared by task summaries and Next. */
export const batchShardStateCountsSchema = z.object({
  running: count,
  waitingCapacity: count,
  queued: count,
  inReview: count,
  done: count,
  blockedOrError: count,
});

/** The aggregate projection attached to Rust Board task-list and detail rows. */
export const batchSummarySchema = batchItemCountsSchema.extend({
  shardCount: count,
  shardStates: batchShardStateCountsSchema,
  totalItems: count,
  /** `done` plus `approved`, as exposed by the service summary. */
  doneItems: count,
  failedItems: count,
  reviewMode: z.enum(["final", "wave"]),
});

/** The serialized question is intentionally opaque; this projection only signals that it is open. */
export const batchQuestionProjectionSchema = z.record(z.string(), z.unknown());

/** One shard's read-only status in GET /v1/tasks/{id}. */
export const batchShardViewSchema = z.object({
  shardIndex: count,
  phase: z.enum([
    "queued",
    "working",
    "wave_reviewing",
    "wave_changes",
    "pr_publishing",
    "pr_reviewing",
    "merging",
    "closing",
    "done",
    "cancelled",
    "blocked",
    "error",
  ]),
  currentWave: count,
  reviewedWave: count,
  reviewedHead: head.nullable(),
  head: head.nullable(),
  pr: z.object({ url: z.httpUrl(), head }).nullable(),
  itemCounts: batchItemCountsSchema,
  activeRole: z.enum(["worker", "reviewer"]).nullable(),
  waitReason: z.string().nullable(),
  question: batchQuestionProjectionSchema.nullable(),
});

export type BatchItemCounts = z.infer<typeof batchItemCountsSchema>;
export type BatchShardStateCounts = z.infer<typeof batchShardStateCountsSchema>;
export type BatchSummary = z.infer<typeof batchSummarySchema>;
export type BatchQuestionProjection = z.infer<
  typeof batchQuestionProjectionSchema
>;
export type BatchShardView = z.infer<typeof batchShardViewSchema>;
