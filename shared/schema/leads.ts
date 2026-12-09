import { z } from "zod";
import { laneKeyListSchema } from "./lane-keys";
import { papercutRepositorySchema } from "./repository-identity";

const leadStateSchema = z.enum(["open", "promoted", "dropped", "closed"]);

const leadTagSchema = z.string().regex(/^[a-z][a-z0-9-]{0,31}$/);

/** Spec 026: tags Queue owns, with their display names. They list ahead of free-form tags. */
export const RESERVED_LEAD_TAGS: Readonly<Record<string, string>> = {
  papercut: "Papercut",
};

const leadTagsSchema = z
  .array(leadTagSchema)
  .max(32)
  .refine((tags) => new Set(tags).size === tags.length, "Duplicate tag");

/** The lead facts list surfaces read without bodies: board cards, selector counts, roadmap counts and lane leads. The narrow board read satisfies it. */
export type LeadListFacts = {
  id: string;
  title: string;
  state: z.infer<typeof leadStateSchema>;
  lanes: z.infer<typeof laneKeyListSchema>;
  repositories: z.infer<typeof papercutRepositorySchema>[];
  projectKey?: string;
  /** Nucleus#1543: a parked lead is off the to-do list and excluded from planning counts. */
  parked?: { revisitAt: string | null } | null;
};

/**
 * Spec 026 board read: one narrow card per planning-list row — list metadata, a bounded body
 * preview, and the tag, park and dispatch facts the Triage card shows. Opening a record still
 * reads the complete body and history through item.get; this projection never carries bodies,
 * versions or history, so its size does not grow with them.
 */
export const LEAD_PREVIEW_MAX = 400;

export const boardLeadSchema = z
  .object({
    id: z.string(),
    projectKey: z.string().optional(),
    title: z.string(),
    /** First characters of the body for the card snippet; never the whole body. */
    preview: z.string().max(LEAD_PREVIEW_MAX),
    repositories: z.array(papercutRepositorySchema),
    lanes: laneKeyListSchema.default([]),
    tags: leadTagsSchema.default([]),
    state: z.enum(["open", "promoted"]),
    version: z.number().int().positive(),
    /** Recorded timestamps for the card's age. */
    createdAt: z.string().optional(),
    updatedAt: z.string().optional(),
    /** Nucleus#1543: parked leads leave the to-do list; the card shows the reason and the revisit date. */
    parked: z
      .object({ reason: z.string(), revisitAt: z.string().nullable() })
      .strict()
      .nullable()
      .default(null),
    /** Nucleus#2031: the task a promoted item was dispatched to; the board joins its live facts by id. */
    promotedTaskId: z.string().nullable().default(null),
    /**
     * Nucleus#2031: the live task's facts for the card, joined from the board's task
     * list. Present only while the task has not finished; the card names it
     * (`#2019 · Working`) instead of the Promoted state.
     */
    dispatchedTask: z
      .object({ reference: z.string(), phaseLabel: z.string() })
      .strict()
      .nullable()
      .default(null),
  })
  .strict();

export type BoardLead = z.infer<typeof boardLeadSchema>;

/** Link facts for a lead outside the card set that an open decision links: enough to place the decision, never a body. */
export const boardLeadLinkSchema = z
  .object({
    id: z.string(),
    lanes: laneKeyListSchema.default([]),
    repositories: z.array(papercutRepositorySchema),
  })
  .strict();

export type BoardLeadLink = z.infer<typeof boardLeadLinkSchema>;
