import { z } from "zod";

/**
 * Spec 058 rollout step 3 (task 621): one worker-to-worker message, recorded once
 * and shown to both tasks. `status` follows delivery: `queued` waits for the
 * recipient role's next turn, `delivered` reached its thread, `expired` names a
 * recipient that finished before delivery. A message carries information only;
 * nothing in it changes any task state, and no authority ever rides on one.
 */
export const agentMessageRecordSchema = z.object({
  id: z.string(),
  /** Content identity for the duplicate rule: sender, recipient, role and text digest. */
  contentKey: z.string(),
  /**
   * A task id, or `project:<key>` for a planner or named agent sender (its label is
   * fromReference). `operator` is a person speaking in the task's own ACP thread
   * (Spec 065); it is the one sender with no agent behind it.
   */
  fromTaskId: z.string(),
  fromRole: z.enum(["worker", "reviewer", "planner", "agent", "executor", "operator"]),
  fromAgentId: z.string().nullable().default(null),
  fromReference: z.string().nullable().default(null),
  fromProject: z.string().nullable().default(null),
  fromHostId: z.string().min(1).nullable().optional(),
  /** A task id, or `project:<key>` for a planner or named agent recipient (its project is toProjectKey). */
  toTaskId: z.string(),
  toRole: z.enum(["worker", "reviewer", "planner", "agent", "executor"]),
  toAgentId: z.string().nullable().default(null),
  toReference: z.string().nullable().default(null),
  toHostId: z.string().min(1).nullable().optional(),
  /** A planner or named-agent recipient's project: its messages wait in that project's inbox while no thread is live. */
  toProjectKey: z.string().min(1).nullable().optional(),
  /** A named project agent's name; null for the project planner. */
  toAgentName: z.string().min(1).nullable().optional(),
  /** The task whose planner ladder a planner recipient is: its own planner first, then the project's. */
  toLadderTaskId: z.string().min(1).nullable().optional(),
  /**
   * The service-issued reply handle bound to this message's sender at send time
   * (nucleus#1387): an opaque address back to that sender, usable by this message's
   * recipient only, until `replyExpiresAt`. Null on messages recorded before handles
   * existed. A handle names no thread and grants nothing but delivering a message.
   */
  replyTo: z.string().nullable().default(null),
  /** When the reply handle stops working; null when the record has no handle. */
  replyExpiresAt: z.string().nullable().default(null),
  /** The message this one replies to through that message's reply handle, when it is a reply. */
  inReplyTo: z.string().nullable().default(null),
  textDigest: z.string(),
  /** The message body itself, bounded to the send limit; both tasks' detail shows it. */
  text: z.string().min(1),
  status: z.enum(["queued", "uncertain", "delivered", "expired"]),
  /** Durable host-bound send fence; if still present after interruption, delivery is unknown. */
  deliveryIntentAt: z.string().optional(),
  deliveryHostId: z.string().min(1).optional(),
  deliveryIntentState: z.enum(["intent", "refused"]).optional(),
  createdAt: z.string(),
  deliveredAt: z.string().nullable().default(null),
  /** Last delivery wait or failure reason while the message sits queued. */
  error: z.string().default(""),
});

export type AgentMessageRecord = z.infer<typeof agentMessageRecordSchema>;
