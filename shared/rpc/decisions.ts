import { defineRpc } from "../rpc";
import { z } from "zod";
import { decisionStateFilterSchema, decisionViewSchema } from "../schema/decisions";

export const decisionGet = defineRpc({
  name: "decision.get",
  input: z.object({ id: z.string().min(1), project: z.string().min(1).optional() }).strict(),
  output: decisionViewSchema,
});

export const decisionList = defineRpc({
  name: "decision.list",
  input: z
    .object({
      status: decisionStateFilterSchema,
      asker: z.string().min(1).optional(),
      project: z.string().min(1).optional(),
      task: z.string().min(1).optional(),
      lead: z.string().min(1).optional(),
      papercut: z.string().min(1).optional(),
    })
    .strict(),
  output: z.array(decisionViewSchema),
});

const answerFields = {
  project: z.string().min(1).optional(),
  id: z.string().min(1),
  version: z.number().int().positive(),
  answeredBy: z.string().min(1).max(240),
  relayed: z.boolean().default(true),
  note: z.string().default(""),
  overtakes: z.array(z.string().min(1).max(160)).max(100).default([]),
};

export const decisionAnswer = defineRpc({
  name: "decision.answer",
  input: z.union([
    z.object({ ...answerFields, optionId: z.string().min(1) }).strict(),
    z
      .object({
        ...answerFields,
        answer: z.string().trim().min(1).max(48000),
        basedOnOptionId: z.string().min(1).optional(),
      })
      .strict(),
  ]),
  output: decisionViewSchema,
});
