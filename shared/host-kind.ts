import { z } from "zod";

/**
 * A project's chosen host kind. The engine runs on the T3 host alone, so it is the
 * only kind; no host is built in as a default, and a live task never changes its host.
 */
export const hostKindSchema = z.enum(["t3code"]);
export type HostKind = z.infer<typeof hostKindSchema>;
