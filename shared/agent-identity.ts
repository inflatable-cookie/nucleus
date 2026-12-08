/** Versioned, canonical Nucleus identity. Native IDs remain opaque. */
const PREFIX = "nucleus-agent:v1:";

export function formatAgentId(hostId: string, nativeAgentId: string): string {
  if (!hostId || !nativeAgentId) throw new Error("Host and native agent identity are required");
  return PREFIX + JSON.stringify([hostId, nativeAgentId]);
}
