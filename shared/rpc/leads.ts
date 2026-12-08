import { defineRpc } from "../rpc";
import { z } from "zod";
import { boardLeadLinkSchema, boardLeadSchema } from "../schema/leads";

/**
 * Narrow read for the board's planning lists (Queue, Planning, Lanes, the project
 * selector and Triage cards). `cards` holds every open lead plus every promoted lead that still
 * has a repository without a draft/task target — exactly the records the Pipeline projection
 * shows. `links` holds promoted leads outside that set which an open decision links, so decision
 * placement keeps its lanes and scoping without downloading promoted history.
 */
export const leadBoard = defineRpc({
  name: "lead.board",
  input: z.object({}).strict(),
  output: z
    .object({
      cards: z.array(boardLeadSchema),
      links: z.array(boardLeadLinkSchema),
      // The Rust adapter derives these from the planning items it already read.
      activity: z
        .array(
          z.object({
            project: z.string(),
            id: z.string(),
            at: z.string().nullable(),
            taskIds: z.array(z.string()),
          }),
        )
        .optional(),
    })
    .strict(),
});
