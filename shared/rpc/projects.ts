import { defineRpc } from "../rpc";
import {
  projectQuerySchema,
  projectSchema,
  projectSetPlannerInputSchema,
  projectUpsertInputSchema,
  repositorySettingsSchema,
} from "../schema/projects";
import { z } from "zod";
import { responsibleThreadViewSchema } from "../schema/project-settings";

export const repositories = defineRpc({
  name: "repositories",
  input: z.object({}).strict(),
  output: z.array(repositorySettingsSchema),
});

export const projectUpsert = defineRpc({
  name: "project.upsert",
  input: projectUpsertInputSchema,
  output: projectSchema,
});

/**
 * The assignment response, carrying the participant identity ticket when the
 * calling thread named itself as its project's planner.
 */
export const projectSetPlanner = defineRpc({
  name: "project.set-planner",
  input: projectSetPlannerInputSchema,
  output: projectSchema.extend({
    participantTicket: z.string().min(1).optional(),
  }),
});

export const projectGet = defineRpc({
  name: "project.get",
  input: projectQuerySchema,
  output: projectSchema
    .extend({
      plannerRoutingIssue: z.string().optional(),
      responsibleThread: responsibleThreadViewSchema.optional(),
    })
    .nullable(),
});

export const projects = defineRpc({
  name: "projects",
  input: z.object({}).strict(),
  output: z.array(projectSchema),
});
