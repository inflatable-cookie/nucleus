import { z } from "zod";

/**
 * A project's chosen host kind. No host is built in as a default: `paseo`,
 * `t3code` and `bb` are equal optional hosts, selected per repository or
 * operator preference and never changed on a live task.
 */
export const hostKindSchema = z.enum(["paseo", "t3code", "bb"]);
export type HostKind = z.infer<typeof hostKindSchema>;
export const DEFAULT_HOST_KIND: HostKind | null = null;

/** The host names an operator reads, by host kind. */
export const HOST_KIND_LABELS: Record<HostKind, string> = {
  paseo: "Paseo",
  t3code: "T3Code",
  bb: "BB",
};

/**
 * Compatibility classification for recorded host IDs: old Paseo server IDs
 * were opaque, while T3Code and BB use reserved prefixes. This is not proof
 * that an arbitrary ID is registered or authorized.
 */
export function hostKindOf(hostId: string | null | undefined): HostKind {
  if (typeof hostId !== "string") return "paseo";
  if (hostId.startsWith("t3code:")) return "t3code";
  // Spec 062: a BB host identity is `bb:<hash of the real data directory>`.
  if (hostId.startsWith("bb:")) return "bb";
  return "paseo";
}
