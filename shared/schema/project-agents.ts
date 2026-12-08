import { z } from "zod";
import { projectAgentNameSchema } from "./projects";

/**
 * Task 1110: a project's named agents are its non-task threads — planners,
 * leads and the coordinators of a cross-section. Registration records the
 * thread, its host and its purpose and issues a participant ticket; listing
 * reads each entry's live state from its host.
 *
 * Live state is `running`, `idle`, `archived`, `gone` or `unknown`. A host that
 * cannot be read, or a thread it cannot describe, is `unknown` — never `gone`.
 */
const projectAgentStateSchema = z.enum(["running", "idle", "archived", "gone", "unknown"]);

export const projectAgentViewSchema = z
  .object({
    name: projectAgentNameSchema,
    purpose: z.string().min(1).max(400),
    agentId: z.string().min(1).max(300),
    hostId: z.string().min(1).max(240),
    state: projectAgentStateSchema,
    /** The host's last activity stamp for the thread, or null when it could not be read. */
    lastSeen: z.string().nullable(),
    /** The project's fallback planner: the thread `to: {project}` resolves to. */
    fallback: z.boolean(),
  })
  .strict();
