import { z } from "zod";

const timestamp = z.number().int();

export const mcpTokenSchema = z.strictObject({
  id: z.string().min(1),
  name: z.string().min(1),
  createdAtMs: timestamp,
  lastUsedAtMs: timestamp.nullable(),
  revokedAtMs: timestamp.nullable(),
});
export type McpToken = z.infer<typeof mcpTokenSchema>;

export const mcpTokenListSchema = z.array(mcpTokenSchema);

export const createdMcpTokenSchema = mcpTokenSchema.extend({
  token: z.string().min(1),
});
export type CreatedMcpToken = z.infer<typeof createdMcpTokenSchema>;

export const createMcpTokenInputSchema = z.strictObject({
  name: z.string().trim().min(1),
});
export type CreateMcpTokenInput = z.infer<typeof createMcpTokenInputSchema>;
