import type { Project, ProjectSettingsRow } from "../shared/board-contracts";

/* Repository naming and refusal text shared by the Projects list, Add project and an opened project. */

export type ProjectRepository = Project["repositories"][number];
export const identityOf = (repo: ProjectRepository) => repo.origin ?? repo.path;
const folderName = (path: string) => path.split(/[\\/]/).filter(Boolean).at(-1) ?? path;
/** A repository's name: its `owner/name`, else its folder name. A checkout path never shows. */
export const repositoryLabel = (repo: ProjectRepository) =>
  repo.origin || folderName(repo.path) || "Repository";

/**
 * Repositories still in implicit projects: the `repo-<hash>` project made on first
 * sight of a repository, holding only it and still named after it. The store lets
 * a named project absorb one of these and refuses a repository in any other
 * project, so only these are offered. A renamed implicit project counts as named.
 */
export function implicitRepositories(rows: readonly ProjectSettingsRow[]): ProjectRepository[] {
  const repositories: ProjectRepository[] = [];
  for (const entry of rows) {
    // The TypeScript engine hashed 20 hex digits; the Rust engine writes the
    // full SHA-256 of the origin. Both name an implicit project.
    if (!/^repo-[0-9a-f]+$/.test(entry.project.key)) continue;
    const [repository] = entry.project.repositories;
    if (entry.project.repositories.length !== 1 || repository === undefined) continue;
    if (entry.project.name !== folderName(identityOf(repository))) continue;
    repositories.push(repository);
  }
  return repositories.sort((a, b) =>
    repositoryLabel(a).localeCompare(repositoryLabel(b), undefined, { sensitivity: "base" }),
  );
}

/** A refusal in the server's words, with host paths cut to their last folder. */
export function withoutHostPaths(text: string): string {
  return text.replaceAll(
    /(?:~|\/(?:Users|Volumes|home|private|var|tmp|opt|srv|mnt))(?:\/[^\s'"`,;:()]+)+/g,
    (path) => folderName(path),
  );
}
