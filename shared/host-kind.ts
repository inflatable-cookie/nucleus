import { z } from "zod";

/**
 * A project's chosen host kind. No host is built in as a default: `paseo`,
 * `t3code` and `bb` are equal optional hosts, selected per repository or
 * operator preference and never changed on a live task.
 */
export const hostKindSchema = z.enum(["paseo", "t3code", "bb"]);
export type HostKind = z.infer<typeof hostKindSchema>;
export const DEFAULT_HOST_KIND: HostKind | null = null;
