import type { z } from "zod";

/** Bind a route to the schema that gives its handler a typed input. */
export function route<S extends z.ZodType>(
  schema: S,
  handler: (input: z.output<S>) => Promise<unknown>,
): (input: unknown) => Promise<unknown> {
  return (input) => handler(schema.parse(input));
}
