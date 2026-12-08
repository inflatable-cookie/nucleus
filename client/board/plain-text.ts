const UUID_TEXT = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;
const HASH_TEXT = /\b(?:[0-9a-f]{40}|[0-9a-f]{64})\b/gi;

/** Card content stays readable while identifiers and digests remain available in record detail. */
export function plainCardText(value: string): string {
  return value.replaceAll(UUID_TEXT, "task").replaceAll(HASH_TEXT, "details");
}
