import { defineRpc } from "../rpc";
import { uiBoardSchema } from "../schema/state";
import { z } from "zod";

export const uiSnapshot = defineRpc({
  name: "queue.ui-snapshot",
  input: z.object({ revision: z.number().int().nonnegative().optional() }).strict(),
  output: uiBoardSchema,
});
