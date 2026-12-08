/** Spec 019 lane helpers. Pure matching and attachment rules; lane discovery is Planning's search (shared/lane-finder.ts). */
export const LANE_KEY_PATTERN = /^(?!\.{1,2}$)[A-Za-z0-9._-]+$/;

/** Normalise a git remote or `owner/name` to Queue's origin slug. */
export function normalizeRepositoryOrigin(value: string): string | null {
  const trimmed = value.trim().replace(/\.git$/i, "");
  const hosted = trimmed.match(
    /(?:github\.com[:/]|gitlab\.com[:/]|bitbucket\.org[:/])([^/]+\/[^/#?]+)$/i,
  );
  const slug = hosted ? hosted[1] : trimmed;
  if (slug === undefined || !/^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(slug)) return null;
  return slug.toLowerCase();
}
