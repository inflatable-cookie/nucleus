/** The action hints a lead detail carries. A case supplies its own refusals. */
export type LeadActionHints = {
  check: string | null;
  approve: string | null;
  drop: string | null;
  reopen: string | null;
  park: string | null;
  promoteTo: string | null;
  promote: { origin: string; reason: string | null }[];
};

/** Action hints returned by the lead detail fixture. A case supplies its own refusals. */
export function leadActionHints(
  repositories: readonly { origin: string }[],
  overrides: Partial<LeadActionHints> = {},
): LeadActionHints {
  return {
    check: null,
    approve: "Check the brief first",
    drop: null,
    reopen: "Only a dropped lead can be reopened",
    park: null,
    promoteTo: null,
    promote: repositories.map(({ origin }) => ({
      origin,
      reason: "Approve the checked version first",
    })),
    ...overrides,
  };
}
