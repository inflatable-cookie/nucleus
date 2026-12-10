# Publication gate

Status: active
Owner: Nucleus maintainers
Audience: agents, reviewers and operators

`effigy check` runs `npm run publication:check` (`scripts/check-publication.mjs`)
to keep private names, machine paths and local evidence out of the repository.

## What the gate scans

The check reads every blob and symlink target recorded in the Git index
(`git ls-files -z --stage` and `git cat-file --batch`), including filenames and
decoded JSON string literals. Untracked files and unstaged edits are ignored.

It rejects:

- private names loaded from the local denylist, without echoing the matched name;
- absolute home or volume paths (macOS, Linux, Windows user-home paths and
  mounted volume roots), except the narrow prefixes listed in
  `syntheticVolumeFixtures`;
- log files, HTML diff captures, non-asset images and binary blobs outside the
  exact fixture files listed in `syntheticArtifactFixtures`.

## Denylist resolution across worktrees

Denylist configuration stays untracked and local to the operator’s machine.
`publicationDenylist` resolves the input in order:

1. `NUCLEUS_PUBLICATION_DENYLIST` from the process environment or the
   checkout’s `.agents.local.env` (resolved relative to the checkout root; a
   configured path that does not exist fails).
2. `.publication-denylist` in the checkout root.
3. For linked Git worktrees (task, review, baseline and milestone QA worktrees)
   that do not define their own override in step 1 or 2, the primary checkout’s
   `.agents.local.env` (`NUCLEUS_PUBLICATION_DENYLIST`, unless overridden in the
   environment) or `.publication-denylist`, resolved via `git rev-parse` and
   `git worktree list --porcelain`.

Because task worktrees inherit the primary checkout’s denylist, `effigy check`
applies the same private-name rules in every worktree as on `main`. When no
denylist resolves and zero private names are loaded (for example, an unconfigured
clone or CI run), `scripts/check-publication.mjs` fails rather than passing
silently.

CI reads the denylist from the `NUCLEUS_PUBLICATION_DENYLIST` repository
secret, writes it to a private file in the run's scratch root and points the
variable of the same name at that file. A missing secret fails the run before
QA starts.

## Documented false positives

Ordinary words or technical compounds that contain a denylisted substring are
not rewritten when they do not name a private project. Instead,
`documentedFalsePositives` in `scripts/check-publication.mjs` maps each exact
tracked file path to the exact ordinary phrase(s) to mask before private-name
matching. Other occurrences in the same file, and the same phrase in unlisted
files, still fail.

| File | Reason |
| --- | --- |
| [retired/N5.csv](../quality/code/retired/N5.csv) | Ordinary hyphenated patch verb compound in retired module note |
