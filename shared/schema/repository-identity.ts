import { z } from "zod";

export const papercutRepositorySchema = z
  .object({ origin: z.string().min(1), path: z.string().min(1) })
  .strict();
